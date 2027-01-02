//! Executors: where a build's checkout lives and its steps run. [`local::Local`] runs on
//! this host under `hgl-ai cap`; [`ssh::Ssh`] drives a remote over one owned ssh
//! connection (a proxy builder, docs/build.md §2a). Both check out with the same git
//! sequence ([`checkout`]) and leave nothing behind ([`Executor::cleanup`]).
//!
//! Everything here blocks; async callers use `spawn_blocking`.

pub(crate) mod fetch;
pub mod launch;
pub mod local;
mod memory;
#[cfg(target_os = "linux")]
pub(crate) mod mounts;
pub use local::ccache::{CxxStore, RustSeed};
pub mod record;
pub(crate) mod resource;
pub use crate::cap::remote_helper;
pub(crate) mod remote_owner;
pub mod route;
pub(crate) mod source;
pub mod ssh;
pub(crate) mod toolchain;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use crate::build::Platform;

pub(crate) const RETIRED_BUILD_PREFIX: &str = "stale-build-";

/// Identity of the replaceable roots a recorded executor gives to its recipe steps.
#[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BuildRoots {
    pub(crate) root: String,
    pub(crate) generation: u64,
}

impl BuildRoots {
    const RECORD: &str = "tmp/build-generation";

    pub(crate) fn read(dir: &Path) -> std::io::Result<Option<Self>> {
        let record = dir.join(Self::RECORD);
        match record.symlink_metadata() {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => return Ok(None),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        }
        Ok(serde_json::from_slice(&std::fs::read(record)?).ok())
    }

    pub(crate) fn forget(dir: &Path) -> std::io::Result<()> {
        match std::fs::remove_file(dir.join(Self::RECORD)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }

    pub(crate) fn record(&self, dir: &Path) -> std::io::Result<()> {
        let mut stamp = tempfile::NamedTempFile::new_in(dir.join("tmp"))?;
        serde_json::to_writer(&mut stamp, self).map_err(std::io::Error::other)?;
        stamp.persist(dir.join(Self::RECORD)).map_err(|e| e.error)?;
        Ok(())
    }
}

/// Native builder paths. Only the step executes the staged program.
pub struct CxxTools {
    pub launcher: PathBuf,
    pub ccache: PathBuf,
}

/// A request to stop: hooks run once, at [`Cancel::cancel`] or at once when added after it.
#[derive(Clone, Default)]
pub struct Cancel(Arc<CancelGate>, Option<Arc<CancelGate>>);

#[derive(Default)]
struct CancelGate {
    /// The first stop, and the build of a newer landing if that is why. One write has both, and
    /// needs no lock: see [`Cancel::request_stop`].
    stopped: OnceLock<Option<String>>,
    state: Mutex<CancelState>,
}

/// Inherited by blocking lane work, including Git queries and helpers that have no
/// driver step. A stuck cap gets a second signal after its cleanup grace.
#[derive(Clone, Default)]
pub(crate) struct BuildStop {
    pub stop: Cancel,
    pub kill: Cancel,
}

tokio::task_local! {
    pub(crate) static BUILD_STOP: BuildStop;
}

pub(crate) fn build_stop() -> BuildStop {
    BUILD_STOP.try_with(Clone::clone).unwrap_or_default()
}

#[derive(Default)]
struct CancelState {
    next: u64,
    hooks: Vec<(u64, Box<dyn Fn() + Send>)>,
    #[cfg(all(test, feature = "integration"))]
    refused: Option<std::sync::mpsc::Sender<()>>,
}

/// Removes its hook when dropped.
pub struct Hook {
    cancel: Cancel,
    id: u64,
}

impl Drop for Hook {
    fn drop(&mut self) {
        let mut s = self
            .cancel
            .0
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        s.hooks.retain(|(i, _)| *i != self.id);
    }
}

impl Cancel {
    /// A deadline cannot wait for an in-flight spawn or its hooks. Refuse
    /// subsequent launches now. The hook registered by the current spawn
    /// is collected under the usual lock once that spawn returns.
    pub(crate) fn request_stop(&self) -> bool {
        let already = self.0.stopped.set(None).is_err();
        let cancel = self.clone();
        tokio::task::spawn_blocking(move || cancel.cancel());
        already
    }

    pub fn cancel(&self) {
        let run_hooks = self.begin_cancel();
        run_hooks();
    }

    /// [`Self::cancel`] for the build `by` of a newer landing. A stop that came before this
    /// one keeps its own reason.
    pub(crate) fn cancel_for(&self, by: &str) {
        let run_hooks = self.begin_stop(Some(by.into()));
        run_hooks();
    }

    /// The build that the first stop named, if that was [`Self::cancel_for`].
    pub(crate) fn replaced_by(&self) -> Option<String> {
        self.0.stopped.get().cloned().flatten()
    }

    /// Close the launch gate before sending the verdict. Run hooks after
    /// releasing the coordinator lock since a hook may block.
    pub(crate) fn begin_cancel(&self) -> impl FnOnce() + use<> {
        self.begin_stop(None)
    }

    fn begin_stop(&self, by: Option<String>) -> impl FnOnce() + use<> {
        let hooks = {
            let mut s = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
            // An earlier stop stands.
            let _ = self.0.stopped.set(by);
            std::mem::take(&mut s.hooks)
        };
        move || {
            for (_, h) in hooks {
                h();
            }
        }
    }

    /// Told each time that a [`ResourceWait`] with this request finds its resource taken.
    #[cfg(all(test, feature = "integration"))]
    pub(crate) fn refusals(&self) -> std::sync::mpsc::Receiver<()> {
        let (tx, rx) = std::sync::mpsc::channel();
        self.0.state.lock().unwrap().refused = Some(tx);
        rx
    }

    /// The same request (a clone of it).
    pub fn same(&self, other: &Cancel) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    pub fn is_cancelled(&self) -> bool {
        self.1
            .as_ref()
            .is_some_and(|build| build.stopped.get().is_some())
            || self.0.stopped.get().is_some()
    }

    /// The scheduler forwards build stops to the child, but an earlier hook
    /// may still be running. Consult the original decision at launch, too.
    pub(crate) fn for_worker(&self, build: &Cancel) -> Self {
        if self.same(build) {
            self.clone()
        } else {
            Self(self.0.clone(), Some(build.0.clone()))
        }
    }

    /// Serialize the final spawn and stop-hook registration with cancellation.
    /// Do setup before this call and wait for the child only after it returns.
    pub(crate) fn launch<T, E, F: Fn() + Send + 'static>(
        &self,
        start: impl FnOnce() -> Result<(T, F), E>,
    ) -> Result<Option<(T, Hook)>, E> {
        // Always take the build lock first. Both decisions stay fenced until
        // the child is registered, even before the forwarding hook fires.
        let _build = self
            .1
            .as_ref()
            .map(|b| b.state.lock().unwrap_or_else(|e| e.into_inner()));
        let mut s = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
        if self.is_cancelled() {
            return Ok(None);
        }
        let (child, stop) = start()?;
        let id = s.next;
        s.next += 1;
        s.hooks.push((id, Box::new(stop)));
        Ok(Some((
            child,
            Hook {
                cancel: self.clone(),
                id,
            },
        )))
    }

    pub fn hook(&self, f: impl Fn() + Send + 'static) -> Hook {
        let mut s = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
        let id = s.next;
        s.next += 1;
        if self.0.stopped.get().is_some() {
            drop(s);
            f();
        } else {
            s.hooks.push((id, Box::new(f)));
        }
        Hook {
            cancel: self.clone(),
            id,
        }
    }
}

/// One wait across cross-process file locks and step reservations.
/// In-process releases and cancellation wake it immediately. An external
/// holder has no channel here, so retry as for the scheduler's shared ledger.
pub(crate) struct ResourceWait {
    what: &'static str,
    cancel: Cancel,
    _hook: Hook,
    tx: std::sync::mpsc::SyncSender<()>,
    rx: std::sync::mpsc::Receiver<()>,
    deadline: Option<std::time::Instant>,
}

impl ResourceWait {
    pub fn new(cancel: &Cancel) -> Self {
        Self {
            deadline: Some(std::time::Instant::now() + crate::driver::SDK_WAIT),
            ..Self::unbounded("SDK preparation", cancel)
        }
    }

    /// A wait that only its end or the cancel ends.
    pub fn unbounded(what: &'static str, cancel: &Cancel) -> Self {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let wake = tx.clone();
        let hook = cancel.hook(move || {
            let _ = wake.try_send(());
        });
        Self {
            what,
            cancel: cancel.clone(),
            _hook: hook,
            tx,
            rx,
            deadline: None,
        }
    }

    pub fn wake(&self) -> std::sync::mpsc::SyncSender<()> {
        self.tx.clone()
    }

    #[cfg(test)]
    pub(crate) fn notified(&self) {
        let _idle = crate::service::suspend_budget();
        self.rx.recv().expect("the wait owns a sender");
    }

    pub fn check(&self) -> Result<(), String> {
        self.remaining().map(drop)
    }

    pub fn remaining(&self) -> Result<Duration, String> {
        if self.cancel.is_cancelled() {
            return Err("stopped".into());
        }
        let Some(deadline) = self.deadline else {
            return Ok(Duration::MAX);
        };
        deadline
            .checked_duration_since(std::time::Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or_else(|| format!("{} exceeded its wait budget", self.what))
    }

    pub fn again(&self) -> Result<(), String> {
        let _idle = crate::service::suspend_budget();
        let _ = self.rx.recv_timeout(Duration::from_millis(250));
        self.check()
    }

    pub fn lock(&self, path: &Path) -> Result<crate::lock::FileLock, String> {
        self.until(|| crate::lock::FileLock::try_lock(path))
    }

    /// Try to take a lock until `take` has it.
    pub fn until<T>(
        &self,
        mut take: impl FnMut() -> std::io::Result<Option<T>>,
    ) -> Result<T, String> {
        loop {
            self.check()?;
            if let Some(guard) = take().map_err(|e| format!("{} lock: {e}", self.what))? {
                return Ok(guard);
            }
            #[cfg(all(test, feature = "integration"))]
            if let Some(refused) = &self.cancel.0.state.lock().unwrap().refused {
                let _ = refused.send(());
            }
            self.again()?;
        }
    }
}

/// What to check out.
#[derive(Debug, Clone)]
pub struct Checkout {
    pub train_base: Vec<String>,
    pub author: crate::config::CommitIdentity,
    pub id: String,
    pub repo: String,
    pub url: String,
    pub head: String,
    pub base: Option<String>,
    pub issue: u64,
    /// A `build shell` checkout: under `shells/`, which a builder's startup cleanup of
    /// `jobs/` leaves alone.
    pub shell: bool,
    /// The build slot to check out in (hgl-ai#1064): its directory, whose checkout is
    /// updated in place, so that only the files that differ get a new time.
    pub slot: Option<String>,
    /// A worktree build (hgl-ai#1321): where `head`, a commit object that is on no branch
    /// and not on `origin`, is read from on this host (a git directory or a bundle).
    pub worktree: Option<String>,
}

/// Where a build runs: paths on the executor's host (`/`-separated).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Workspace {
    pub src: String,
    pub build: String,
    pub tmp: String,
    /// The job directory [`Executor::cleanup`] removes; `None` for a tree that is not ours.
    pub job: Option<String>,
    /// The clone the checkout is a worktree of.
    pub clone: Option<String>,
    /// The commit the checkout merged `head` onto, where it had a base.
    pub base_sha: Option<String>,
    /// `job` is a build slot: [`Executor::cleanup`] removes its `build` and `tmp` and
    /// keeps its checkout and Cargo outputs for the change's next build.
    pub slot: bool,
}

impl Workspace {
    fn git_dependency_dir(&self) -> String {
        format!("{}/git-dependencies", self.tmp)
    }
}

/// In a build's scratch: its own checks program, which its steps only read.
pub(crate) const JUDGE_DIR: &str = "checks";

/// Short, unique within this plan, including on case-insensitive hosts.
pub(crate) fn step_tmp(root: &str, index: usize) -> String {
    format!("{root}/s{index}")
}

/// Why a checkout did not happen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Prep {
    /// A prerequisite is missing (the head, a merge): the build is not run.
    NotRun(String),
    /// The remote did not answer.
    Unreachable(String),
}

/// One step to run.
#[derive(Debug, Clone)]
pub struct StepSpec {
    /// Read-only grant selected by the supervisor, independent of recipe variables.
    pub cxx_seed: Option<PathBuf>,
    /// Apply the kill limit to the recorded step slice and its nested scopes.
    pub limit_slice: bool,
    /// Verify and drain the per-step macOS profile before releasing the permit.
    pub track_profile: bool,
    /// The native executor publishes the slice name here for live RSS accounting.
    pub slice: Option<crate::driver::SliceRegistration>,
    /// A supervisor-prepared directory on the execution host. Internal preflight
    /// commands keep their executor's own temporary directory.
    pub scratch: Option<String>,
    /// Cargo paths assigned by the supervisor.
    pub cargo: Option<CargoPaths>,
    pub name: String,
    pub script: String,
    /// Relative to the checkout.
    pub cwd: String,
    pub env: Vec<(String, String)>,
    pub mem_bytes: u64,
    pub time: Duration,
    /// A per-process address-space limit where the cap uses one (off for sanitizers).
    pub address_limit: bool,
    /// The pool admitted this step, so its cap takes no share of the host.
    pub pooled: bool,
    /// Allow debugging within the same sandbox for a profiled macOS step.
    pub macos_debug: bool,
}

/// Writable Cargo paths come from the task or the builder's cache lease.
#[derive(Debug, Clone)]
pub enum CargoPaths {
    Task { home: PathBuf },
    BuilderLease(PathBuf),
}

/// How a step ended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StepRun {
    /// Set only when the process launch succeeds.
    pub launched: Option<std::time::Instant>,
    /// When its end was seen, before anything is cleaned up after it.
    pub ended: Option<chrono::DateTime<chrono::Utc>>,
    pub exit: Option<i32>,
    pub wall: Duration,
    pub cpu: Option<Duration>,
    pub peak: Option<u64>,
    /// The most it was sampled to hold that the kernel cannot take back (`memory`).
    pub held: Option<u64>,
    pub cap: Option<u64>,
    /// `memory` or `time`.
    pub limit: Option<&'static str>,
    pub stopped: bool,
    /// The connection dropped or step supervision failed. The lane must recover.
    pub unreachable: bool,
    /// It could not start.
    pub error: Option<String>,
}

/// One observation of the verified installations and the ability to add more.
#[derive(Debug, Clone)]
pub struct HgraphInventory {
    pub commits: std::collections::BTreeMap<String, String>,
    pub can_provision: bool,
}

/// One observation for the producer's environment, cache key and read grants.
#[derive(Debug, PartialEq, Eq, serde::Serialize)]
pub struct ResourceSdks {
    pub prefixes: std::collections::BTreeMap<String, String>,
    pub commits: Option<std::collections::BTreeMap<String, String>>,
    pub readable: Vec<PathBuf>,
}

/// Health of an executor's host, for its builder record.
#[derive(Debug, Clone, Default)]
pub struct Probe {
    pub hgraph_sdks: Option<HgraphInventory>,
    pub free_gb: Option<u64>,
    pub toolchains: std::collections::BTreeMap<String, String>,
    pub missing_toolchains: std::collections::BTreeSet<String>,
}

/// What an executor's takeover did (docs/build.md §2b, BUILD-19).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Takeover {
    /// Every writable root was replaced: a new generation of job directories and clones,
    /// and every build slot no live process holds is to be discarded.
    pub replaced: bool,
    /// The generation of roots the lane uses now.
    pub generation: Option<u64>,
    /// Records of former holders found.
    pub records: usize,
    /// Processes of former holders signalled.
    pub killed: usize,
    /// Records live processes hold (an outgoing builder's, hgl-ai#1122).
    pub live: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostError {
    Unreachable(String),
    Failed(String),
}

impl HostError {
    pub(crate) fn into_reason(self) -> String {
        let (Self::Unreachable(why) | Self::Failed(why)) = self;
        why
    }
}

/// What one cleanup pass could not do: each step is tried, then all are reported, one
/// failure a line.
#[derive(Default)]
pub(crate) struct Unremoved(Vec<String>);

impl Unremoved {
    /// Keep a failed step's reason: `None` then. An unreachable host ends the pass.
    pub(crate) fn take<T>(&mut self, done: Result<T, HostError>) -> Result<Option<T>, HostError> {
        match done {
            Ok(v) => Ok(Some(v)),
            Err(HostError::Failed(why)) => {
                self.0.push(why);
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    /// [`Self::take`] of a removal: `false` where it failed.
    pub(crate) fn note(&mut self, removed: Result<(), HostError>) -> Result<bool, HostError> {
        Ok(self.take(removed)?.is_some())
    }

    pub(crate) fn into_result(self) -> Result<(), HostError> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(HostError::Failed(self.0.join("\n")))
        }
    }
}

impl From<HostError> for Prep {
    fn from(e: HostError) -> Prep {
        match e {
            HostError::Unreachable(r) => Prep::Unreachable(r),
            HostError::Failed(r) => Prep::NotRun(r),
        }
    }
}

/// The copies of one attempt. One that a later copy replaced counts too.
#[derive(Debug, Default)]
pub struct Spent {
    pub files: usize,
    pub bytes: u64,
    /// Each file has the whole limit of bytes for itself.
    pub each: bool,
    /// By its place the file that was last copied there.
    pub sources: std::collections::BTreeMap<PathBuf, PathBuf>,
}

impl Spent {
    /// For files that no step declared: the bytes of one count for no other.
    pub fn each() -> Self {
        Self {
            each: true,
            ..Self::default()
        }
    }
    fn add(&mut self, bytes: u64, from: &Path, to: &Path) {
        self.sources.insert(to.into(), from.into());
        self.files += 1;
        if !self.each {
            self.bytes += bytes;
        }
    }
}

/// Keep the source versions across attempts, while saving each attempt's
/// copies separately. Never unlink a recipe's files in the checkout.
pub struct ArtifactTarget<'a> {
    pub dir: &'a Path,
    /// A file below one of these directories, the first that has it, keeps its directories
    /// from there. Any other is saved by its name alone, as all are where this is empty.
    pub below: &'a [String],
    /// What this attempt has saved in `dir` already. It keeps its names.
    pub kept: &'a [PathBuf],
    /// What this attempt has used of its limits.
    pub spent: &'a mut Spent,
    pub seen: &'a mut std::collections::BTreeSet<(PathBuf, String)>,
    /// The most bytes of one attempt.
    pub limit: u64,
    pub again: &'a mut dyn Again,
}

/// Whether to copy a file again after a fault of the host (hgl-ai#4038). Such a fault says
/// nothing of the change.
pub trait Again {
    /// Wait until the next try. `false`: there is none, so the file is lost.
    fn again(&mut self, cancel: &Cancel) -> bool;
    /// A file was copied, so the host is well.
    fn copied(&mut self) {}
}

/// The tries that `[builder.waits]` allows, as it is at each of them.
pub struct Tries {
    waits: crate::waits::Live,
    /// The first fault since a copy went well.
    since: Option<std::time::Instant>,
}

impl Tries {
    pub fn new(waits: crate::waits::Live) -> Self {
        Self { waits, since: None }
    }
}

impl Again for Tries {
    fn again(&mut self, cancel: &Cancel) -> bool {
        let waits = self.waits.get();
        let since = self.since.get_or_insert_with(std::time::Instant::now);
        if since.elapsed() + waits.artifact_retry > waits.artifact_copy {
            return false;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let _hook = cancel.hook(move || {
            let _ = tx.send(());
        });
        let _ = rx.recv_timeout(waits.artifact_retry);
        !cancel.is_cancelled()
    }
    fn copied(&mut self) {
        self.since = None;
    }
}

/// The builder's host failed, and not the change.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct HostFault(pub String);

/// What the artifacts of one step may take, `step_artifacts_mib`. The running builds share
/// it, so a change counts for each step that ends after it.
#[derive(Clone, Debug)]
pub struct ArtifactLimit(Arc<std::sync::atomic::AtomicU64>);
impl Default for ArtifactLimit {
    fn default() -> Self {
        Self::of(ARTIFACT_LIMIT)
    }
}
impl ArtifactLimit {
    pub fn of(bytes: u64) -> Self {
        Self(Arc::new(bytes.into()))
    }
    pub fn get(&self) -> u64 {
        self.0.load(std::sync::atomic::Ordering::Relaxed)
    }
    pub fn set(&self, bytes: u64) {
        self.0.store(bytes, std::sync::atomic::Ordering::Relaxed);
    }
}

/// How many artifact paths each step lists in hub records, `step_artifacts_listed` (hgl-ai#8916).
/// `usize::MAX` means no cut.
#[derive(Clone, Debug)]
pub struct ArtifactsListed(Arc<std::sync::atomic::AtomicUsize>);
impl Default for ArtifactsListed {
    fn default() -> Self {
        Self::of(crate::build::DEFAULT_ARTIFACTS_LISTED)
    }
}
impl ArtifactsListed {
    pub fn of(limit: usize) -> Self {
        Self(Arc::new(limit.into()))
    }
    pub fn get(&self) -> usize {
        self.0.load(std::sync::atomic::Ordering::Relaxed)
    }
    pub fn set(&self, limit: usize) {
        self.0.store(limit, std::sync::atomic::Ordering::Relaxed);
    }
}

/// What [`Executor::collect`] made of the files that match.
#[derive(Debug, Default)]
pub struct Collected {
    pub files: Vec<PathBuf>,
    /// The files that it did not keep, each with the reason (hgl-ai#3897). One that this
    /// attempt has a newer copy of, or that was seen before, is not among them.
    pub left_out: Vec<String>,
    /// The files that a fault of the host kept from being copied, each with the fault.
    pub lost: Vec<String>,
}

impl Collected {
    /// `name` comes from the step, so it is made fit to show.
    pub fn leave(&mut self, name: &str, why: impl std::fmt::Display) {
        let name = crate::redact::single_line(name, 200);
        note(&mut self.left_out, format!("{name} {why}"));
    }
    /// The same for a fault of the host.
    pub fn lose(&mut self, name: &str, why: impl std::fmt::Display) {
        let name = crate::redact::single_line(name, 200);
        let why = crate::redact::single_line(&why.to_string(), 200);
        note(&mut self.lost, format!("{name}: {why}"));
    }
    /// Add what a later pass over the same patterns did not keep.
    pub fn also(&mut self, left_out: Vec<String>, lost: Vec<String>) {
        left_out
            .into_iter()
            .for_each(|left| note(&mut self.left_out, left));
        lost.into_iter().for_each(|lost| note(&mut self.lost, lost));
    }
    /// The first of the files that were left out, and how many more.
    pub fn why(&self) -> Option<String> {
        first(&self.left_out).map(|files| format!("artifact left out: {files}"))
    }
    /// The same for a fault of the host.
    pub fn fault(&self) -> Option<HostFault> {
        first(&self.lost).map(|files| {
            HostFault(format!(
                "the builder could not copy an artifact (waits.artifact_copy): {files}"
            ))
        })
    }
}

fn note(files: &mut Vec<String>, file: String) {
    if !files.contains(&file) {
        files.push(file);
    }
}

fn first(files: &[String]) -> Option<String> {
    const SHOWN: usize = 3;
    let shown = files.get(..SHOWN).unwrap_or(files);
    let more = match files.len() - shown.len() {
        0 => String::new(),
        n => format!("; and {n} more"),
    };
    (!shown.is_empty()).then(|| format!("{}{more}", shown.join("; ")))
}

/// Whether `file` is one of `files`. Their directory may take two spellings for one name, so
/// the files are compared and not the names.
fn is_one_of<'a>(file: &Path, mut files: impl Iterator<Item = &'a PathBuf>) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let id = |p: &Path| std::fs::symlink_metadata(p).map(|m| (m.dev(), m.ino()));
    id(file).is_ok_and(|file| files.any(|f| id(f).is_ok_and(|f| f == file)))
}

impl ArtifactTarget<'_> {
    /// Where the files of the directory `from` are saved.
    fn place(&self, from: &str) -> PathBuf {
        let parts = |path: &str| -> Vec<String> {
            let path = path.replace('\\', "/");
            let named = path.split('/').filter(|part| !matches!(*part, "" | "."));
            named.map(str::to_owned).collect()
        };
        let from = parts(from);
        let roots = self.below.iter().filter(|root| !root.is_empty());
        let rest = roots
            .filter(|_| !from.iter().any(|part| part == ".."))
            .find_map(|root| from.strip_prefix(&parts(root)[..]));
        let mut place = self.dir.to_path_buf();
        place.extend(rest.into_iter().flatten());
        place
    }
    /// How many bytes a file of `size` may take, or why it does not fit.
    fn room(&self, size: u64) -> Result<u64, String> {
        let show = crate::cap::format_size;
        if self.spent.files >= ARTIFACT_FILES {
            return Err(format!(
                "({}): a step keeps at most {ARTIFACT_FILES} files",
                show(size)
            ));
        }
        let room = self.limit.saturating_sub(self.spent.bytes);
        if size > room {
            let used = match self.spent.bytes {
                0 => String::new(),
                used => format!(", {} used", show(used)),
            };
            return Err(format!(
                "({}): a step keeps {} of artifacts (step_artifacts_mib){used}",
                show(size),
                show(self.limit)
            ));
        }
        Ok(room)
    }
    /// Whether `to` is one of the kept files.
    fn keeps(&self, to: &Path) -> bool {
        is_one_of(to, self.kept.iter())
    }
    /// Why `from` cannot be saved at `to`: this attempt has saved another file there, and
    /// files with their directories are asked for by their paths. Where all are saved by
    /// their names alone, the later one replaces the first.
    fn taken(&self, from: &Path, to: &Path) -> Option<String> {
        let others = self.spent.sources.iter().filter(|(_, of)| *of != from);
        if self.below.is_empty() || !is_one_of(to, others.map(|(to, _)| to)) {
            return None;
        }
        let path = to.strip_prefix(self.dir).unwrap_or(to).to_string_lossy();
        let path = crate::redact::single_line(&path, 200);
        Some(format!("has the path of another artifact, {path}"))
    }
}

const INDEX_TREE: &[&str] = &["--no-replace-objects", "write-tree"];

fn conflict_args<'a>(base: &'a str, head: &'a str) -> [&'a str; 8] {
    [
        "--no-replace-objects",
        "merge-tree",
        "--write-tree",
        "--no-messages",
        "--name-only",
        "-z",
        base,
        head,
    ]
}

fn merge_args<'a>(start: &'a str, head: &'a str) -> [&'a str; 6] {
    [
        "--no-replace-objects",
        "merge-tree",
        "--write-tree",
        "--no-messages",
        start,
        head,
    ]
}

pub(crate) const MERGES: &[&str] = &["--no-replace-objects"];

/// The rest of [`MERGES`] for each merge. Git takes the attributes of one commit for a whole
/// command, so each merge has a command of its own.
pub(crate) fn merge_lines(merges: &[(&str, &str)]) -> String {
    let lines = merges.iter().map(|(start, head)| {
        format!("--attr-source={start} merge-tree --write-tree --no-messages {start} {head}\n")
    });
    lines.collect()
}

/// What a Git command gets besides its arguments. A command line has no room for a whole
/// group (hgl-ai#8061).
#[derive(Clone, Copy, Debug)]
pub enum Lines<'a> {
    /// One command reads them all.
    Read(&'a str),
    /// One command for each, with its words as the last arguments, all in one guarded
    /// process. The first failure ends it.
    Each(&'a str),
}

impl<'a> Lines<'a> {
    pub(crate) fn text(self) -> &'a str {
        match self {
            Self::Read(text) | Self::Each(text) => text,
        }
    }

    /// The shell command that takes the lines on its standard input for `command`.
    fn shell(self, command: &str) -> String {
        match self {
            Self::Read(_) => command.into(),
            Self::Each(_) => {
                format!("while read -r line; do {command} $line </dev/null || exit; done")
            }
        }
    }
}

/// The directories to grant for running `program`: where it is and where its link leads.
fn program_dirs(program: &Path) -> impl Iterator<Item = PathBuf> {
    [Some(program.to_owned()), program.canonicalize().ok()]
        .into_iter()
        .flatten()
        .filter_map(|p| p.parent()?.canonicalize().ok())
}

const FETCH_MAIN: &[&str] = &[
    "fetch",
    "--no-auto-maintenance",
    "--no-write-fetch-head",
    "origin",
    "+refs/heads/main:refs/remotes/origin/main",
];

/// The recipe inputs needed before its selected steps run.
#[derive(Default)]
pub struct FetchInputs<'a> {
    pub steps: &'a [&'a crate::recipe::Step],
    pub sources: &'a [crate::recipe::Source],
}

pub trait Executor: Send + Sync {
    /// `local`, `container` or `ssh`.
    fn kind(&self) -> &'static str;
    /// Identity and generation of the replaceable roots, if recorded.
    fn build_roots(&self) -> Option<BuildRoots> {
        None
    }
    fn image_digest(&self) -> Option<&str> {
        None
    }
    fn platform(&self) -> Platform;
    /// The prefix of SDK `name` on the executor's host, if configured.
    fn sdk(&self, name: &str) -> Option<String>;
    /// Every SDK configured on the executor's host, by name: steps see them all
    /// (`HGL_SDK_<NAME>`); `needs` only requires one.
    fn sdk_names(&self) -> Vec<String>;
    fn resource_rust(
        &self,
        _checkout: &Path,
        _locked: Option<(&Path, &Path)>,
        _log_dir: &Path,
        _cancel: &Cancel,
    ) -> Result<crate::cache::fetch_env::Rust, String> {
        Err("no local Rust toolchain".into())
    }
    fn resource_git(
        &self,
        _dir: &Path,
        _args: &[&str],
        _remote: Option<&Path>,
        _cancel: &Cancel,
    ) -> std::io::Result<Out> {
        Err(std::io::Error::other("no local resource transport"))
    }
    fn resource_sdks(&self) -> std::io::Result<ResourceSdks> {
        Err(std::io::Error::other("no local SDK grants"))
    }
    fn hgraph_sdks(&self) -> Option<HgraphInventory> {
        None
    }
    /// Verified tag -> commit, including installations served read-only.
    fn hgraph_inventory(&self) -> Option<std::collections::BTreeMap<String, String>> {
        self.hgraph_sdks().map(|sdk| sdk.commits)
    }
    /// Return the selected (tag, commit) for revalidation before each use. `waiting` gets
    /// what an installation waits for at the step pool, and `None` when that ends.
    fn provision_hgraph_sdk(
        &self,
        _ws: &Workspace,
        _recipe: &crate::Recipe,
        _opts: &crate::driver::Options,
        _compiler: Option<&str>,
        _cancel: &Cancel,
        _waiting: &mut dyn FnMut(Option<crate::build::AdmissionWait>),
    ) -> Result<Option<(String, String)>, String> {
        Ok(None)
    }
    fn has_tool(&self, tool: &str) -> Result<bool, HostError>;
    /// Why an installed `tool:` cannot run where steps do, such as a sandbox that denies
    /// what it writes (hgl-ai#1842). Its step is not run; the other steps still are.
    /// A probe writes to `log`, is bounded in time and ends when `cancel` fires.
    fn tool_blocked(&self, _tool: &str, _log: &Path, _cancel: &Cancel) -> Option<String> {
        None
    }
    /// Run Git on this executor's host.
    fn git(&self, cwd: &str, args: &[&str]) -> Result<Out, HostError>;
    /// Run Git on this executor's host, preserving raw stdout bytes.
    fn git_bytes(&self, _cwd: &str, _args: &[&str]) -> Result<RawOut, HostError> {
        Err(HostError::Failed(
            "this executor gives Git no raw output".into(),
        ))
    }
    /// [`Executor::git`] with `lines`, so that one guarded process answers many questions.
    fn git_input(&self, _cwd: &str, _args: &[&str], _lines: Lines<'_>) -> Result<Out, HostError> {
        Err(HostError::Failed("this executor gives Git no input".into()))
    }
    /// [`Executor::git`] for a fetch, which writes only `cwd`. It has the limit
    /// `waits.fetch_main`, and a cancel ends it: no command of it writes there then.
    fn git_until(&self, cwd: &str, args: &[&str], _cancel: &Cancel) -> Result<Out, HostError> {
        self.git(cwd, args)
    }
    /// Read the tree represented by the checkout's index.
    fn index_tree(&self, src: &str, _repo: &str) -> Result<Out, HostError> {
        self.git(src, INDEX_TREE)
    }
    /// Replay a checkout merge.
    fn merge_tree(
        &self,
        src: &str,
        _repo: &str,
        start: &str,
        head: &str,
    ) -> Result<Out, HostError> {
        self.git(src, &merge_args(start, head))
    }
    /// Replay these merges in one guarded process, each with the attributes of its first
    /// commit. Each clean one prints its tree on a line. One that is not fails them all.
    fn merge_trees(
        &self,
        src: &str,
        _repo: &str,
        merges: &[(&str, &str)],
    ) -> Result<Out, HostError> {
        self.git_input(src, MERGES, Lines::Each(&merge_lines(merges)))
    }
    /// Diagnose a refused merge without parsing Git's human-readable messages.
    fn conflict_paths(
        &self,
        src: &str,
        _repo: &str,
        base: &str,
        head: &str,
    ) -> Result<Out, HostError> {
        self.git(src, &conflict_args(base, head))
    }
    /// Update origin/main in a checkout registered by tree.
    fn fetch_main(&self, src: &str, _repo: &str, cancel: &Cancel) -> Result<(), HostError> {
        if self.git_until(src, FETCH_MAIN, cancel)?.ok {
            Ok(())
        } else {
            Err(HostError::Failed("cannot fetch origin/main".into()))
        }
    }
    /// Check out `c` in a job directory of its own.
    fn prepare(&self, c: &Checkout) -> Result<Workspace, Prep>;
    /// Fetch a declared pin into this job's scratch using the checkout's Git transport.
    fn stage_git(
        &self,
        _ws: &Workspace,
        _dep: &crate::recipe::GitDependency,
        _url: &str,
    ) -> Result<String, HostError> {
        Err(HostError::Failed(
            "this executor does not stage Git dependencies".into(),
        ))
    }
    /// On a network-isolated executor, fill the cache the step's Cargo will use.
    fn fetch_git_cargo(
        &self,
        _ws: &Workspace,
        _mirror: &str,
        _cargo: Option<&CargoPaths>,
        _log_dir: &Path,
        _cancel: &Cancel,
    ) -> Result<(), String> {
        Ok(())
    }
    /// Fill the dependency caches the steps then read offline, before the first step:
    /// never inside a step's profile, with network, and running no project code (no
    /// build scripts, no package scripts, no checkout configuration). Its logs go into
    /// `log_dir`. `Err` says why; the build is then not run, never failed (hgl-ai#555).
    /// `dir` is the unit's directory in the checkout, `.` for the checkout itself. It has
    /// the default lockfiles. `inputs.steps` are the selected steps, which can name further
    /// Cargo manifests relative to their working directories.
    /// It also stages `inputs.sources` (hgl-ai#636) and returns each one's variable and
    /// directory; an executor that does not stage them returns none, and a step that
    /// needs one is not run.
    fn fetch_dependencies(
        &self,
        _ws: &Workspace,
        _dir: &str,
        _cargo: Option<&CargoPaths>,
        _inputs: FetchInputs<'_>,
        _log_dir: &Path,
        _cancel: &Cancel,
    ) -> Result<Vec<(String, String)>, String> {
        Ok(Vec::new())
    }
    /// Only a native builder lane has a supervisor-owned cache store.
    fn cxx_store(
        &self,
        _ws: &Workspace,
        _repo: &str,
        _url: &str,
        _cancel: &Cancel,
    ) -> Option<CxxStore> {
        None
    }
    /// The trial of a seed for Rust output. Only a native builder lane has it. It changes the
    /// times of the sources. An error: the build folder is not fit for a build.
    fn rust_seed(
        &self,
        _ws: &Workspace,
        _repo: &str,
        _url: Option<&str>,
        _gib: u32,
        _cancel: &Cancel,
    ) -> Result<Option<RustSeed>, HostError> {
        Ok(None)
    }
    /// The bytes that incremental compiling keeps for this build, where they can be seen.
    fn incremental_bytes(&self, _ws: &Workspace) -> Option<u64> {
        None
    }
    /// Optional compiler cache. Foreground and remote executors default to off.
    fn stage_ccache(
        &self,
        _ws: &Workspace,
        _source: &crate::recipe::Source,
        _log_dir: &Path,
        _cancel: &Cancel,
    ) -> Option<CxxTools> {
        None
    }
    /// Check a gate checkout for executor-specific prerequisites before its recipe starts.
    /// `dir` is as for [`Executor::fetch_dependencies`].
    fn gate_preflight(
        &self,
        _ws: &Workspace,
        _dir: &str,
        _log: &Path,
        _cancel: &Cancel,
    ) -> Option<String> {
        None
    }
    /// Prepare the selected step directories and return their parent on this
    /// executor's host. In-memory executors do not need filesystem backing.
    fn prepare_step_dirs(&self, ws: &Workspace, _indices: &[usize]) -> Result<String, HostError> {
        Ok(ws.tmp.clone())
    }
    fn step_dialect(&self) -> ssh::Dialect {
        ssh::Dialect::Posix
    }
    /// Run one step, its stdout and stderr together in `log` (a local file).
    fn run_step(&self, ws: &Workspace, step: &StepSpec, log: &Path, cancel: &Cancel) -> StepRun;
    /// Copy the files matching `patterns` (relative to the step's `cwd`; `$VAR` from
    /// `env`) into `dest`, stopping at `cancel`; returns the copies, what it left out and
    /// what a fault of the host lost.
    fn collect(
        &self,
        ws: &Workspace,
        cwd: &str,
        patterns: &[String],
        env: &[(String, String)],
        target: ArtifactTarget<'_>,
        cancel: &Cancel,
    ) -> Collected;
    /// Remove the job directory and its worktree. Always called after `prepare` succeeded.
    fn cleanup(&self, ws: &Workspace) -> Result<(), HostError>;
    /// End every command that may still write in the checkout `dir` (in any, for `None`).
    /// `Ok` is proof that none does.
    fn settle(&self, _dir: Option<&str>) -> Result<(), HostError> {
        Ok(())
    }
    /// The same for checkout `key` when `dir` could not be resolved on disk.
    fn settle_for(&self, dir: Option<&str>, _key: Option<&str>) -> Result<(), HostError> {
        self.settle(dir)
    }
    /// Retry every former command, including those with no writable roots.
    fn sweep_commands(&self) -> Result<(), HostError> {
        self.settle(None)
    }
    /// The same for every command that may write outside each of the directories `others`.
    fn settle_outside(&self, _others: &[String]) -> Result<(), HostError> {
        Ok(())
    }
    /// The same for a new checkout `key` (or any new checkout of the host, for `None`).
    fn settle_outside_for(&self, others: &[String], _key: Option<&str>) -> Result<(), HostError> {
        self.settle_outside(others)
    }
    /// The local unit command launcher, absent on a proxy.
    fn unit_launcher(&self) -> Option<&launch::Launcher> {
        None
    }
    /// The same for every command of tree, which may still take a checkout.
    fn settle_tree(&self) -> Result<(), HostError> {
        Ok(())
    }
    /// Whether some command is not proven gone, before another try to end it.
    fn unsettled(&self) -> bool {
        false
    }
    /// From now until the cleanup of `ws`, its dependencies and sources are downloaded into
    /// its own output directory: it reads none that another build's fetch has stored.
    /// Nothing to do for an executor that shares none.
    fn keep_apart(&self, _ws: &Workspace) -> Result<(), HostError> {
        Ok(())
    }
    /// Its `changed` returns when `unsettled` may have changed, where that is told.
    fn kept_changes(&self) -> Option<tokio::sync::watch::Receiver<()>> {
        None
    }
    /// Whether this executor keeps the record `nonce` of a former command that is not
    /// proven gone. An error: a process of it still runs.
    fn keeps(&self, _nonce: &str) -> Result<bool, HostError> {
        Ok(false)
    }
    /// Whether this executor currently holds a kept record `nonce` (without probing processes).
    fn has_kept(&self, _nonce: &str) -> bool {
        self.unsettled()
    }
    /// Set aside the missing proof for that record: it holds no checkout any more.
    fn set_aside(&self, _nonce: &str) -> Result<(), HostError> {
        Ok(())
    }
    /// Bind the lane's hub lease `(locks, generation)` to this executor before its takeover
    /// (BUILD-19: `owner/<locks>.<generation>` on a remote). No-op for executors that do
    /// not use remote owner markers.
    fn set_owner(&self, _locks: i128, _generation: u64) -> Result<(), HostError> {
        Ok(())
    }
    /// The `locks` of the highest owner marker on a remote, which a rebuilt hub no longer
    /// knows. `None` without one.
    fn last_owner(&self) -> Result<Option<u128>, HostError> {
        Ok(None)
    }
    /// Whether the remote has refused a command of this owner for a higher one.
    fn superseded(&self) -> bool {
        false
    }
    /// During a cooperative same-host handover (hgl-ai#1122), temporarily adopt the live
    /// outgoing builder's active remote owner marker and root generation while it finishes
    /// its in-flight builds, verifying that marker is still the highest on the remote.
    fn adopt_owner(
        &self,
        _locks: i128,
        _generation: u64,
        _root_generation: u64,
    ) -> Result<(), HostError> {
        Ok(())
    }
    /// Take over what former holders of the executor left running, before anything is
    /// cleaned (BUILD-19): kill each recorded command, and replace the roots no
    /// container proves free of a writer. An executor that records nothing takes nothing
    /// over.
    /// `cancel` stops it where it waits or runs a child (a provisioning), at a shutdown.
    fn take_over(&self, _cancel: &Cancel) -> Result<Takeover, HostError> {
        Ok(Takeover::default())
    }
    /// End what the builder process `owner` left running, which has ended beside this one.
    /// Unlike [`Executor::take_over`] this leaves the roots alone, so builds can run meanwhile
    /// (hgl-ai#4955). `true`: a command that is not proven gone may still write in them, so
    /// no build may start before the next `take_over`, and that one waits for those that run.
    fn end_left(&self, _owner: u32) -> Result<bool, HostError> {
        Ok(false)
    }
    /// Sweep retired local roots alongside active builds.
    fn clean_older(&self, _keep: &std::collections::BTreeSet<String>) -> Result<(), HostError> {
        Ok(())
    }
    /// Remove every job directory left by an earlier run of this builder, but those named
    /// in `keep` (an outgoing builder's, hgl-ai#1122).
    fn clean_all(&self, keep: &std::collections::BTreeSet<String>) -> Result<(), HostError>;
    /// Existing Cargo slot directory names in the executor's platform directory.
    fn cargo_cache_slots(&self) -> Result<Vec<String>, HostError>;
    /// Absolute directory for a slot's Cargo intermediates on this executor's host.
    fn cargo_cache_path(&self, slot: &str) -> String;
    /// Size of a slot in bytes, or zero when Cargo did not create it.
    fn cargo_cache_size(&self, path: &str) -> Result<u64, HostError>;
    fn remove_cargo_cache(&self, path: &str) -> Result<(), HostError>;
    fn probe(&self, tools: &[String]) -> Result<Probe, HostError>;
    /// An interactive shell in the checkout, with the build's environment.
    fn shell(&self, ws: &Workspace, env: &[(String, String)]) -> std::io::Result<i32>;
}

/// What a finished command printed.
#[derive(Debug, Clone, Default)]
pub struct Out {
    pub ok: bool,
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// What a finished command printed, with raw stdout bytes.
#[derive(Debug, Clone, Default)]
pub struct RawOut {
    pub ok: bool,
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: String,
}

impl From<RawOut> for Out {
    fn from(o: RawOut) -> Self {
        Self {
            ok: o.ok,
            code: o.code,
            stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
            stderr: o.stderr,
        }
    }
}

/// Only the objects and a pinned branch enter the workspace. In particular, Git
/// configuration, templates, fetch diagnostics and the remote URL stay private to
/// the checkout transport. The mirror is new for each run and cleaned with its scratch.
pub(crate) fn stage_git(
    h: &dyn Executor,
    mkdirs: impl FnOnce(&str) -> Result<(), HostError>,
    ws: &Workspace,
    dep: &crate::recipe::GitDependency,
    url: &str,
) -> Result<String, HostError> {
    let mirror = format!("{}/{}", ws.git_dependency_dir(), dep.name);
    mkdirs(&mirror)?;
    let branch = "refs/heads/pinned";
    let refspec = format!("+{}:{branch}", dep.rev);
    for (action, args) in [
        (
            "initializing mirror",
            vec!["init", "--quiet", "--bare", "--template="],
        ),
        (
            "fetching pinned commit",
            vec![
                "fetch",
                "--quiet",
                "--no-tags",
                "--no-write-fetch-head",
                "--no-recurse-submodules",
                "--depth=1",
                "--",
                url,
                &refspec,
            ],
        ),
        ("setting mirror HEAD", vec!["symbolic-ref", "HEAD", branch]),
    ] {
        match h.git(&mirror, &args) {
            Ok(out) if out.ok => {}
            Err(HostError::Unreachable(_)) => return Err(HostError::Unreachable(action.into())),
            _ => return Err(HostError::Failed(action.into())),
        }
    }
    Ok(mirror)
}

fn first_line(s: &str) -> &str {
    s.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("no message")
}

/// The job directory of build `id` under `root`.
pub fn job_dir(root: &str, id: &str) -> String {
    format!("{root}/jobs/{id}")
}

/// Require Git to report the commit it resolved. An empty successful exit is
/// insufficient to establish that a remote fetch or worktree has the object.
fn resolve_commit(h: &local::Local, cwd: &str, rev: &str) -> Result<Option<String>, HostError> {
    let out = h.git(
        cwd,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &format!("{rev}^{{commit}}"),
        ],
    )?;
    let sha = out.stdout.trim_start_matches('\u{feff}').trim();
    Ok((out.ok && crate::check_head(sha).is_ok()).then(|| sha.to_owned()))
}

fn resolve_origin_base(h: &local::Local, clone: &str, base: &str) -> Result<String, Prep> {
    if let Some(sha) = resolve_commit(h, clone, &format!("refs/remotes/origin/{base}"))? {
        return Ok(sha);
    }
    resolve_commit(h, clone, base)?.ok_or_else(|| {
        Prep::NotRun(format!(
            "base {base:?} is neither a branch of origin nor a commit"
        ))
    })
}

fn fetch_checkout(h: &local::Local, clone: &str, repo: &str, args: &[&str]) -> Result<(), Prep> {
    let out = h.git(clone, args)?;
    if out.ok {
        return Ok(());
    }
    let detail = out
        .stderr
        .lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty())
        .unwrap_or("no message");
    let status = out
        .code
        .map_or_else(|| "no exit code".into(), |code| format!("exit {code}"));
    let detail = crate::redact::single_line(detail, 220);
    Err(Prep::NotRun(format!(
        "fetching {repo} ({status}): {detail}"
    )))
}

/// Fetch through the host's configured Git transport, including PR and train pins.
fn fetch_origin(h: &local::Local, clone: &str, c: &Checkout) -> Result<(), Prep> {
    let origin = h.git(clone, &["remote", "get-url", "origin"])?;
    let set = if origin.ok && origin.stdout.trim() == c.url {
        Out {
            ok: true,
            ..Out::default()
        }
    } else if origin.ok {
        h.git(clone, &["remote", "set-url", "origin", &c.url])?
    } else {
        h.git(clone, &["remote", "add", "origin", &c.url])?
    };
    if !set.ok {
        return Err(Prep::NotRun(format!(
            "git remote: {}",
            first_line(&set.stderr)
        )));
    }
    fetch_checkout(h, clone, &c.repo, &["fetch", "--quiet", "origin"])?;
    let has = |rev: &str| -> Result<bool, HostError> {
        Ok(resolve_commit(h, clone, rev)?.as_deref() == Some(rev))
    };
    if !has(&c.head)?
        && let Some(source) = &c.worktree
    {
        fetch_worktree(h, clone, source, &c.head)?;
    }
    if !has(&c.head)? && c.issue > 0 {
        let r = format!("+refs/pull/{0}/head:refs/remotes/origin/pr/{0}", c.issue);
        h.git(clone, &["fetch", "--quiet", "origin", &r])?;
    }
    if !has(&c.head)? {
        fetch_checkout(h, clone, &c.repo, &["fetch", "--quiet", "origin", &c.head])?;
        if !has(&c.head)? {
            return Err(Prep::NotRun(format!(
                "head {} is missing from the {} clone after fetch",
                &c.head[..c.head.len().min(12)],
                c.repo
            )));
        }
    }
    for sha in &c.train_base {
        if !has(sha)? {
            fetch_checkout(h, clone, &c.repo, &["fetch", "--quiet", "origin", sha])?;
        }
    }
    Ok(())
}

/// Reconstruct the coordinator's clean merges using only commits from origin.
fn project_base(
    h: &local::Local,
    clone: &str,
    parts: &[String],
    expected: &str,
) -> Result<String, Prep> {
    let mut ahead = parts[0].clone();
    for head in &parts[1..] {
        let merged = h.git(
            clone,
            &[
                &format!("--attr-source={head}"),
                "merge-tree",
                "--write-tree",
                "--no-messages",
                head,
                &ahead,
            ],
        )?;
        let tree = merged.stdout.trim();
        if !merged.ok || crate::check_head(tree).is_err() {
            return Err(Prep::NotRun(
                "could not reproduce projected train merge".into(),
            ));
        }
        let commit = h.git(clone, &crate::build::train_commit_args(tree, head, &ahead))?;
        ahead = commit.stdout.trim().to_string();
        if !commit.ok || crate::check_head(&ahead).is_err() {
            return Err(Prep::NotRun(
                "could not reproduce projected train commit".into(),
            ));
        }
    }
    if ahead != expected {
        return Err(Prep::NotRun(
            "projected train base differs from request".into(),
        ));
    }
    Ok(ahead)
}

/// Check out `c` under `root`: a bare clone per repository (`clones/<repo>`, fetched),
/// and `jobs/<id>/src` (or the slot's `src`) a detached worktree at `head`, or at `base`
/// with `head` merged.
pub(crate) fn checkout(h: &local::Local, root: &str, c: &Checkout) -> Result<Workspace, Prep> {
    let clone = format!("{}/{}", h.clones_dir().display(), c.repo);
    let job = match &c.slot {
        Some(slot) => slot.clone(),
        None if c.shell => format!("{root}/shells/{}", c.id),
        None => format!("{}/{}", h.jobs_dir().display(), c.id),
    };
    let src = format!("{job}/src");
    // One checkout or removal at a time on the shared clone: git locks its config and
    // refs and fails a second writer at once.
    let _guard = h.lock_clone(&clone)?;
    if !h.exists(&format!("{clone}/HEAD"))? {
        h.mkdirs(&clone)?;
        let o = h.git(&clone, &["init", "--quiet", "--bare"])?;
        if !o.ok {
            return Err(Prep::NotRun(format!("git init: {}", first_line(&o.stderr))));
        }
    }
    // A shared clone whose `core.bare` is not a boolean (hgl-ai#1078) is refused before
    // any use: git would read its working tree from the wrong place.
    let bare = h
        .git(&clone, &["config", "--type=bool", "--get", "core.bare"])
        .map_err(|err| match err {
            HostError::Failed(why) => Prep::NotRun(format!(
                "checking whether the {} clone is bare: {why}",
                c.repo
            )),
            HostError::Unreachable(why) => Prep::Unreachable(format!(
                "checking whether the {} clone is bare: {why}",
                c.repo
            )),
        })?;
    if !bare.ok || bare.stdout.trim() != "true" {
        return Err(Prep::NotRun(format!(
            "clone of {} is not a bare repository: core.bare is not the boolean true",
            c.repo
        )));
    }
    fetch_origin(h, &clone, c)?;
    if resolve_commit(h, &clone, &c.head)?.as_deref() != Some(c.head.as_str()) {
        return Err(Prep::NotRun(format!(
            "head {} is missing from the {} clone after fetch",
            &c.head[..c.head.len().min(12)],
            c.repo
        )));
    }
    let start = match &c.base {
        None => c.head.clone(),
        Some(b) if !c.train_base.is_empty() => {
            for sha in &c.train_base {
                if resolve_commit(h, &clone, sha)?.as_deref() != Some(sha.as_str()) {
                    return Err(Prep::NotRun(
                        "a projected train commit is missing after fetch".into(),
                    ));
                }
            }
            project_base(h, &clone, &c.train_base, b)?
        }
        Some(b) => resolve_origin_base(h, &clone, b)?,
    };
    let ws = Workspace {
        src: src.clone(),
        build: format!("{job}/build"),
        tmp: format!("{job}/tmp"),
        job: Some(job.clone()),
        clone: Some(clone.clone()),
        base_sha: c.base.as_ref().map(|_| start.clone()),
        slot: c.slot.is_some(),
    };
    let in_place = if ws.slot {
        h.remove(&ws.build)?;
        h.remove(&ws.tmp)?;
        let updated = update_in_place(h, &clone, &src, &[&start, &c.head])?;
        if !updated {
            h.remove(&src)?;
        }
        updated
    } else {
        h.remove(&job)?;
        false
    };
    h.mkdirs(&ws.build)?;
    h.mkdirs(&ws.tmp)?;
    let _ = h.git(&clone, &["worktree", "prune"])?;
    if !in_place {
        let add = h.git(
            &clone,
            &["worktree", "add", "--quiet", "--detach", &src, &start],
        )?;
        if !add.ok {
            let _ = remove_job_locked(h, &ws);
            return Err(Prep::NotRun(format!(
                "git worktree add: {}",
                first_line(&add.stderr)
            )));
        }
    }
    let checked_out = resolve_commit(h, &src, "HEAD");
    if !matches!(&checked_out, Ok(Some(sha)) if sha == &start) {
        let _ = remove_job_locked(h, &ws);
        checked_out?;
        return Err(Prep::NotRun(format!(
            "the {} worktree did not resolve to {} after checkout",
            c.repo,
            &start[..start.len().min(12)]
        )));
    }
    if c.base.is_some() {
        let msg = format!(
            "Build merge of {} onto {}",
            &c.head[..12],
            &start[..start.len().min(12)]
        );
        let identity = c.author.git_commit_config();
        let mut args: Vec<&str> = identity.iter().map(String::as_str).collect();
        args.extend(["merge", "--quiet", "--no-edit", "-m", &msg, &c.head]);
        let m = h.git(&src, &args)?;
        if !m.ok {
            let _ = h.git(&src, &["merge", "--abort"]);
            let _ = remove_job_locked(h, &ws);
            return Err(Prep::NotRun(format!(
                "head {} does not merge onto {}",
                &c.head[..12],
                c.base.as_deref().unwrap_or("base")
            )));
        }
    }
    if let Err(e) = prepare_submodules(h, &ws) {
        let _ = remove_job_locked(h, &ws);
        return Err(e);
    }
    Ok(ws)
}

fn prepare_submodules(h: &local::Local, ws: &Workspace) -> Result<(), Prep> {
    if h.exists(&format!("{}/.gitmodules", ws.src))? {
        let s = h.git(
            &ws.src,
            &["submodule", "update", "--init", "--recursive", "--quiet"],
        )?;
        if !s.ok {
            return Err(Prep::NotRun(format!(
                "submodules: {}",
                first_line(&s.stderr)
            )));
        }
    }
    Ok(())
}

/// Fetch the worktree job's commit object `head` into the shared `clone` from the host-local
/// `source` (a git directory or a bundle, checked by [`local::worktree_source`]). Git only
/// reads the source: it writes no ref, no `FETCH_HEAD` and nothing in the requester's
/// worktree, index or branches, and takes no option from the path (it follows `--`). Only
/// the `file` transport is allowed, so no path is read as a remote or a helper. A builder of
/// another OS user needs only read access to the source, a git directory or a bundle: the
/// fetch runs `upload-pack`, which does not apply the ownership check of `safe.directory`
/// (tested with a simulated foreign owner).
fn fetch_worktree(h: &local::Local, clone: &str, source: &str, head: &str) -> Result<(), Prep> {
    let path = local::worktree_source(source).map_err(HostError::Failed)?;
    let o = h.git(
        clone,
        &[
            "-c",
            "protocol.allow=never",
            "-c",
            "protocol.file.allow=always",
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            "--no-recurse-submodules",
            "--",
            &path,
            head,
        ],
    )?;
    let has = resolve_commit(h, clone, head)?.as_deref() == Some(head);
    if !o.ok || !has {
        return Err(Prep::NotRun(format!(
            "worktree commit {} is not in its source: {}",
            &head[..head.len().min(12)],
            first_line(&o.stderr)
        )));
    }
    Ok(())
}

/// Move a slot's existing checkout to `start` (the first of `next`, the commits the
/// job checks out), discarding what the last build left: git writes only the files
/// that differ. `false` when there is no usable checkout.
///
/// The last build's steps could write the checkout, so no git runs in it before its
/// `.git` is written again from the clone, which steps cannot write (a planted
/// repository's configuration would run commands outside the step's profile). A
/// checkout that is not a directory of the slot's own (a link elsewhere) is made
/// again. So is one where the last checkout or a commit of this job has submodules:
/// git trusts a submodule's `.git` in the same way, and `clean` never removes a
/// `.git` a step left in a tracked directory, which a later commit can make a
/// submodule.
fn update_in_place(
    h: &local::Local,
    clone: &str,
    src: &str,
    next: &[&str],
) -> Result<bool, HostError> {
    let dot_git = format!("{src}/.git");
    if !h.is_dir(src)? || !h.exists(&dot_git)? {
        return Ok(false);
    }
    h.remove(&dot_git)?;
    // Its status says nothing: it also reports the `.git` it has just written.
    let _ = h.git(clone, &["worktree", "repair", src])?;
    if !h.exists(&dot_git)? {
        return Ok(false);
    }
    let Some(head) = resolve_commit(h, src, "HEAD")? else {
        return Ok(false);
    };
    for commit in std::iter::once(head.as_str()).chain(next.iter().copied()) {
        let modules = format!("{commit}:.gitmodules");
        if h.git(clone, &["cat-file", "-e", &modules])?.ok {
            return Ok(false);
        }
    }
    let start = next[0];
    for args in [
        &["reset", "--hard", "--quiet"][..],
        &["checkout", "--force", "--detach", "--quiet", start],
        &["clean", "-ffdxq"],
    ] {
        if !h.git(src, args)?.ok {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Remove a job's worktree and directory; of a slot, only its `build` and `tmp`.
pub(crate) fn remove_job(h: &local::Local, ws: &Workspace) -> Result<(), HostError> {
    let _guard = match &ws.clone {
        Some(c) => Some(h.lock_clone(c)?),
        None => None,
    };
    remove_job_locked(h, ws)
}

/// [`remove_job`] with the clone already locked (inside [`checkout`]).
fn remove_job_locked(h: &local::Local, ws: &Workspace) -> Result<(), HostError> {
    let Some(job) = &ws.job else { return Ok(()) };
    if ws.slot {
        // A tree-owned checkout has per-build scratch and keeps its warm
        // target directory. The C++ archive store was committed separately.
        if ws.clone.is_none()
            && ws.tmp.starts_with(&format!("{job}/tmp/"))
            && ws.build == format!("{job}/build")
        {
            h.remove(&format!("{}/ccache", ws.build))?;
            return h.remove(&ws.tmp);
        }
        h.remove(&ws.build)?;
        return h.remove(&ws.tmp);
    }
    if let Some(clone) = &ws.clone
        && h.exists(&format!("{clone}/HEAD"))?
    {
        let _ = h.git(clone, &["worktree", "remove", "--force", &ws.src])?;
    }
    h.remove(job)?;
    if let Some(clone) = &ws.clone
        && h.exists(&format!("{clone}/HEAD"))?
    {
        let _ = h.git(clone, &["worktree", "prune"])?;
    }
    Ok(())
}

pub use crate::recipe::expand_vars;

pub use crate::recipe::{ARTIFACT_FILES, ARTIFACT_LIMIT, wildcard};
/// Why a link, a directory or a device is not kept.
const NOT_REGULAR: &str = "is not a regular file";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_saved_file_keeps_its_directories_from_the_first_root_that_has_it() {
        let below = ["/job/src/units/demo/.", "/job/build/id", "/job/src"].map(String::from);
        let place = |below: &[String], from: &str| {
            let target = ArtifactTarget {
                dir: Path::new("/saved"),
                below,
                kept: &[],
                spent: &mut Default::default(),
                seen: &mut Default::default(),
                limit: 0,
                again: &mut Tries::new(Default::default()),
            };
            target.place(from).display().to_string()
        };
        for (from, to) in [
            ("/job/src/units/demo/./out/bin", "/saved/out/bin"),
            ("/job/src/units/demo", "/saved"),
            ("/job/build/id/target/release", "/saved/target/release"),
            ("/job/src/units/demonstration", "/saved/units/demonstration"),
            ("/job/tmp/out", "/saved"),
            ("/job/src/units/demo/../other", "/saved"),
        ] {
            assert_eq!(place(&below, from), to, "{from}");
            assert_eq!(place(&[], from), "/saved");
        }
    }

    /// A deadline does not wait for a launch under way, and a newer landing's stop does.
    #[tokio::test]
    async fn the_first_stop_decides_why_also_during_a_launch() {
        let cancel = Cancel::default();
        let (entered, launching) = std::sync::mpsc::channel();
        let (go, held) = std::sync::mpsc::channel::<()>();
        let (stopped, hook) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let launcher = &cancel;
            scope.spawn(move || {
                let launched = launcher.launch(|| {
                    entered.send(()).unwrap();
                    held.recv().unwrap();
                    Ok::<_, ()>(((), move || stopped.send(()).unwrap()))
                });
                // Its hook stays until the stop has run it.
                std::mem::forget(launched.unwrap().unwrap().1);
            });
            launching.recv().unwrap();
            let newer = scope.spawn(|| cancel.cancel_for("newer"));
            let already = cancel.request_stop();
            // Before any assertion, so that a failure leaves no thread waiting.
            go.send(()).unwrap();
            newer.join().unwrap();
            assert!(!already, "the deadline is the first");
        });
        hook.recv().unwrap();
        assert_eq!(cancel.replaced_by(), None);

        let cancel = Cancel::default();
        cancel.cancel_for("newer");
        assert!(cancel.request_stop(), "the landing was the first");
        cancel.cancel();
        cancel.cancel_for("newest");
        assert_eq!(cancel.replaced_by().as_deref(), Some("newer"));

        let cancel = Cancel::default();
        cancel.cancel();
        cancel.cancel_for("newer");
        assert_eq!(cancel.replaced_by(), None);
    }

    #[test]
    fn vars_and_wildcards() {
        let env = vec![("B".to_string(), "/b".to_string())];
        assert_eq!(expand_vars("$B/x.xml", &env), "/b/x.xml");
        assert_eq!(expand_vars("${B}x/$NONE", &env), "/bx/$NONE");
        assert_eq!(expand_vars("a$", &env), "a$");
        assert!(wildcard("*.xml", "ctest.xml"));
        assert!(wildcard("t?st-*.xml", "test-1.xml"));
        assert!(!wildcard("*.xml", "ctest.xml.bak"));
    }

    #[test]
    fn cancel_hooks() {
        use std::sync::atomic::{AtomicU32, Ordering};
        let c = Cancel::default();
        let n = Arc::new(AtomicU32::new(0));
        let n2 = n.clone();
        let h = c.hook(move || {
            n2.fetch_add(1, Ordering::SeqCst);
        });
        let n3 = n.clone();
        let gone = c.hook(move || {
            n3.fetch_add(10, Ordering::SeqCst);
        });
        drop(gone);
        c.cancel();
        c.cancel();
        assert_eq!(n.load(Ordering::SeqCst), 1);
        let n4 = n.clone();
        let _late = c.hook(move || {
            n4.fetch_add(100, Ordering::SeqCst);
        });
        assert_eq!(n.load(Ordering::SeqCst), 101);
        drop(h);
    }

    #[test]
    fn default_git_bytes_refuses_lossy_fallback() {
        let exec = crate::selection::tests::FakeExec::default();
        let err = exec
            .git_bytes(".", &["cat-file", "blob", "HEAD:pack.sh"])
            .unwrap_err();
        assert!(matches!(err, HostError::Failed(_)), "{err:?}");
    }
}
