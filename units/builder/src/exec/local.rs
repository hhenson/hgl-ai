//! This host: steps run as `sh -c RUN` under `hgl-ai cap` (memory and time), checkouts
//! under `<work_root>/builder/`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use std::sync::atomic::{AtomicU64, Ordering};

use crate::build::Platform;
use crate::cap::{CapSpec, Method};
use crate::git::Git;

pub(crate) mod ccache;
mod hgraph_sdk;
mod tree;

use super::launch::Launcher;
use super::{
    Cancel, CargoPaths, Checkout, Executor, FetchInputs, HostError, Out, Prep, Probe, RawOut,
    StepRun, StepSpec, Takeover, Unremoved, Workspace, checkout, expand_vars, remove_job, wildcard,
};

struct SourceUse {
    build: String,
    tmp: String,
    _holds: Vec<super::source::Hold>,
    shared: Option<(PathBuf, Cancel)>,
}

pub struct Local {
    platform: Platform,
    /// `<work_root>/builder`: clones and job directories.
    root: PathBuf,
    cxx_cache_bytes: u64,
    source_cache_bytes: u64,
    cxx_history_rows: u16,
    operating: crate::operating::Live,
    sdk: BTreeMap<String, String>,
    sdk_adoption: hgraph_sdk::Adoption,
    git: Git,
    /// The builder's own programs that a step runs, from its configuration.
    programs: Vec<PathBuf>,
    require_seatbelt: bool,
    proxy_port: u16,
    /// The source directories claimed for live builds, by build directory
    /// (hgl-ai#636): each lock is held until the build's cleanup, or its process ends.
    source_holds: std::sync::Mutex<Vec<SourceUse>>,
    deferred_trims: std::sync::Mutex<std::collections::BTreeSet<PathBuf>>,
    /// Starts every child that can change the executor (BUILD-19).
    launcher: Launcher,
    waits: crate::waits::Live,
    /// The builder's host, as an operator names it.
    host: Option<String>,
    /// Apple's compiler, once it is found.
    apple: std::sync::Mutex<Option<crate::cache::apple::Tools>>,
    /// The output directories of the builds that share no download. See
    /// [`Executor::keep_apart`].
    apart: std::sync::Mutex<std::collections::BTreeSet<String>>,
    /// A recorded lane's generation of replaceable roots: `jobs.<n>` and `clone.<n>`.
    /// `None`: `jobs/` and `clones/`, as a foreground build and `build shell` use them.
    generation: Option<AtomicU64>,
    /// A shared hold on the current generation (`generation.<n>.lock`) for this process's
    /// life: cleanup deletes a generation's roots only when no process holds it, so an
    /// outgoing builder's clone outlives a replacing takeover (hgl-ai#1122, #778 r3 F2).
    generation_hold: std::sync::Mutex<Option<crate::lock::FileLock>>,
    /// `[builder] rust_default`: the default of each toolchain root the lane owns.
    rust_default: Option<String>,
    /// `[builder] rust`: `false`, the lane's own rustup home is left unprovisioned.
    rust: bool,
    /// Where the lane finds `cargo` and `rustup`, and the host's own rustup home, to
    /// provision its own; `None`: this process's `PATH` and `RUSTUP_HOME` (else
    /// the home's rustup home).
    toolchain_host: Option<(std::ffi::OsString, Option<PathBuf>)>,
    /// The `hgl-ai` the Seatbelt fetch probe's observer runs as; `None`: this process,
    /// the builder service itself.
    probe_observer: Option<PathBuf>,
}

/// The file naming a recorded lane's generation of roots.
const GENERATION: &str = "generation";
/// How long `podman info` may take before its step is not run (hgl-ai#1842), and its cap.
const PODMAN_PROBE_LIMIT: Duration = Duration::from_secs(60);
const PODMAN_PROBE_MEM: u64 = 2 << 30;

impl Local {
    pub fn new(root: PathBuf, sdk: BTreeMap<String, String>, git: Git) -> Local {
        Local {
            platform: Platform::current().unwrap_or(Platform::Linux),
            root,
            cxx_cache_bytes: 0,
            source_cache_bytes: 8 << 30,
            cxx_history_rows: 1024,
            operating: Default::default(),
            sdk,
            sdk_adoption: Default::default(),
            git,
            programs: Vec::new(),
            require_seatbelt: false,
            proxy_port: 0,
            source_holds: Default::default(),
            deferred_trims: Default::default(),
            launcher: Launcher::unrecorded(),
            generation: None,
            generation_hold: Default::default(),
            rust_default: None,
            rust: true,
            toolchain_host: None,
            probe_observer: None,
            waits: Default::default(),
            host: None,
            apple: Default::default(),
            apart: Default::default(),
        }
    }

    /// Apple's compiler for a step here, on a Mac. A later look only sees that it is still
    /// there, so another choice of `xcode-select` counts from the next start.
    fn apple(&self) -> Result<Option<crate::cache::apple::Tools>, String> {
        if !cfg!(target_os = "macos") {
            return Ok(None);
        }
        let mut known = self.apple.lock().unwrap_or_else(|e| e.into_inner());
        if known.as_ref().is_none_or(|tools| !tools.is_there()) {
            *known = Some(crate::cache::apple::find()?);
        }
        Ok(known.clone())
    }

    /// The waits that a recorded lane follows.
    pub(crate) fn with_waits(mut self, waits: crate::waits::Live) -> Self {
        self.waits = waits;
        self
    }

    /// The host that the errors of a recorded lane name.
    pub fn on_host(mut self, host: &str) -> Self {
        self.host = Some(host.to_owned());
        self
    }

    #[cfg(test)]
    pub(crate) fn on_platform(mut self, platform: Platform) -> Self {
        self.platform = platform;
        self
    }

    pub(crate) fn with_operating(mut self, operating: crate::operating::Live) -> Self {
        self.operating = operating;
        self
    }

    pub(crate) fn cache_limits(
        mut self,
        bytes: Option<u64>,
        rows: Option<std::num::NonZeroU16>,
    ) -> Self {
        if let Some(bytes) = bytes {
            self.source_cache_bytes = bytes;
        }
        if let Some(rows) = rows {
            self.cxx_history_rows = rows.get();
        }
        self
    }

    pub(crate) fn cxx_cache_gib(mut self, gib: u32) -> Self {
        self.cxx_cache_bytes = u64::from(gib) << 30;
        self
    }

    /// Let steps read the directories of these programs (checks).
    pub(crate) fn programs(mut self, programs: impl IntoIterator<Item = PathBuf>) -> Self {
        self.programs = programs.into_iter().collect();
        self
    }

    pub fn proxy_port(mut self, port: std::num::NonZeroU16) -> Self {
        self.proxy_port = port.get();
        self
    }

    pub fn require_seatbelt(mut self, required: bool) -> Self {
        self.require_seatbelt = required;
        self
    }

    /// A builder service's lane (docs/build.md §2b, BUILD-19): every child recorded in
    /// `<root>/records`, its container a slice where cgroups prove it empty, else a
    /// session; job directories and clones in the lane's current generation of roots.
    pub fn recorded(self) -> std::io::Result<Self> {
        self.recorded_with(Method::detect())
    }

    /// [`Local::recorded`] with the containers of `method`.
    pub fn recorded_with(mut self, method: Method) -> std::io::Result<Self> {
        let n = read_generation(&self.root)?;
        let waits = self.waits.clone();
        self.launcher = Launcher::recorded(self.root.join("records"), method)
            .with_waits(waits)
            .on_host(self.host.clone());
        self.generation = Some(AtomicU64::new(n));
        self.hold_generation(n)?;
        Ok(self)
    }

    /// `build shell`'s lane, beside the builder service of this root: it records nothing,
    /// and heeds the service's records.
    pub fn beside_service(mut self) -> Self {
        self.launcher = Launcher::observing(self.root.join("records")).on_host(self.host.clone());
        self
    }

    /// `[builder] rust_default`: the toolchain provisioned as the default of each
    /// toolchain root the lane owns (BUILD-19).
    pub fn rust_default(mut self, channel: Option<String>) -> Self {
        self.rust_default = channel;
        self
    }

    /// `[builder] rust`: `false` for a builder that builds no Rust: its own rustup home
    /// is owned and replaced but not provisioned (no toolchain is seeded or installed).
    pub fn rust(mut self, rust: bool) -> Self {
        self.rust = rust;
        self
    }

    /// The `PATH` where the lane finds `cargo` and `rustup` to provision its rustup
    /// home, and the host's own rustup home it may copy the default from (read only).
    pub fn toolchain_host(
        mut self,
        path: std::ffi::OsString,
        rustup_home: Option<PathBuf>,
    ) -> Self {
        self.toolchain_host = Some((path, rustup_home));
        self
    }

    /// The `hgl-ai` executable the Seatbelt fetch probe's observer runs as, for a process
    /// that is not `hgl-ai` itself (a test binary).
    pub fn probe_observer(mut self, hgl_ai: PathBuf) -> Self {
        self.probe_observer = Some(hgl_ai);
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Hold generation `n` (shared) in place of the one held.
    fn hold_generation(&self, n: u64) -> std::io::Result<()> {
        let hold = crate::lock::FileLock::shared(&generation_lock(&self.root, n))?;
        *self
            .generation_hold
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(hold);
        Ok(())
    }

    /// The lane's root `<kind>.<n>` of its current generation, when recorded.
    fn generation_dir(&self, kind: &str) -> Option<PathBuf> {
        self.generation()
            .map(|n| self.root.join(format!("{kind}.{n}")))
    }

    /// The lane's own rustup home, `toolchain.<n>`, when it owns one: a recorded lane
    /// whose containers prove nothing. A descendant of a step or an install may outlive
    /// it there, so the lane replaces the rustup home with its other roots, and never
    /// lets its children write one it does not own (BUILD-19). A proving lane uses the
    /// account's: no writer of a former holder is left at its takeover.
    pub fn toolchain_dir(&self) -> Option<PathBuf> {
        (self.launcher.proves_empty() == Some(false))
            .then(|| self.generation_dir("toolchain"))
            .flatten()
    }

    /// The lane's own fetch cache, `fetch.<n>`, when recorded.
    pub fn fetch_dir(&self) -> Option<PathBuf> {
        self.generation_dir("fetch")
    }

    /// The rustup home this lane's children use: its own, canonical (as the profiles
    /// grant it), else the account's (`RUSTUP_HOME`, else the home's).
    fn children_rustup_home(&self, home: &Path) -> Option<PathBuf> {
        match self.toolchain_dir() {
            Some(dir) => dir.canonicalize().ok(),
            None => crate::cache::fetch_env::rustup_home(home),
        }
    }

    /// The roots a profiled step and fetch are composed on: the lane's own generation
    /// when recorded, else the builder account's.
    fn seatbelt_roots(&self, home: &Path) -> crate::cache::StepRoots {
        match (self.generation_dir("stepcache"), self.fetch_dir()) {
            (Some(cache), Some(fetch)) => crate::cache::StepRoots {
                cache,
                fetch,
                rustup_home: self.children_rustup_home(home),
            },
            _ => crate::cache::StepRoots {
                cache: crate::cache::builder_cache(home),
                fetch: crate::cache::fetch_cache(home),
                rustup_home: crate::cache::fetch_env::rustup_home(home),
            },
        }
    }

    /// Where verified recipe source archives are kept: `sources.<n>`, or `sources`.
    fn sources_dir(&self) -> PathBuf {
        self.generation_dir("sources")
            .unwrap_or_else(|| self.root.join("sources"))
    }

    /// The lane's writable roots of its current generation: the lane's directory, its
    /// records, job directories, clones, build slots, fetch cache, step cache, source
    /// archives and, where it owns one, rustup home. Each is made where missing, one
    /// level at a time below the lane's directory, and must be a directory, not a link,
    /// of this process's user: else the lane does not serve.
    fn own_roots(&self) -> Result<(), HostError> {
        use std::os::unix::fs::MetadataExt as _;
        // SAFETY: geteuid has no preconditions.
        let me = unsafe { libc::geteuid() };
        let refuse = |p: &Path, why: &str| {
            HostError::Failed(format!("this lane does not serve: {} {why}", p.display()))
        };
        let own = |p: &Path, make: bool| -> Result<(), HostError> {
            match std::fs::symlink_metadata(p) {
                Ok(m) if m.file_type().is_symlink() => Err(refuse(p, "is a link")),
                Ok(m) if !m.is_dir() => Err(refuse(p, "is not a directory")),
                Ok(m) if m.uid() != me => Err(refuse(p, "belongs to another user")),
                Ok(_) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound && make => {
                    match std::fs::create_dir(p) {
                        Ok(()) => Ok(()),
                        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
                        Err(e) => Err(refuse(p, &format!("cannot be made: {e}"))),
                    }
                    .and_then(|()| match std::fs::symlink_metadata(p) {
                        Ok(m) if m.is_dir() && !m.file_type().is_symlink() && m.uid() == me => {
                            Ok(())
                        }
                        _ => Err(refuse(p, "is not a directory of its own")),
                    })
                }
                Err(e) => Err(refuse(p, &format!("cannot be read: {e}"))),
            }
        };
        std::fs::create_dir_all(&self.root)
            .map_err(|e| refuse(&self.root, &format!("cannot be made: {e}")))?;
        own(&self.root, false)?;
        let mut roots = vec![
            self.root.join("records"),
            self.jobs_dir(),
            self.clones_dir(),
            self.cargo_cache_dir(),
        ];
        roots.extend(
            ["fetch", "stepcache", "sources"]
                .iter()
                .filter_map(|k| self.generation_dir(k)),
        );
        roots.extend(self.toolchain_dir());
        for r in &roots {
            let rel = r
                .strip_prefix(&self.root)
                .map_err(|_| refuse(r, "is outside the lane"))?;
            let mut p = self.root.clone();
            for part in rel.components() {
                p.push(part);
                own(&p, true)?;
            }
        }
        Ok(())
    }

    /// Provision the lane's own rustup home before it takes a job (BUILD-19): refused
    /// when the root is not the lane's (a link, another user's), or when there is no
    /// default to give it.
    fn provision(&self, cancel: &Cancel) -> Result<Option<String>, HostError> {
        let Some(dir) = self.toolchain_dir() else {
            return Ok(None);
        };
        if !self.rust {
            // Owned, replaced and named to its children (own_roots made it): nothing to
            // seed for a builder that builds no Rust (hgl-ai#778 r3 7203).
            return Ok(None);
        }
        let refuse = |why: String| HostError::Failed(format!("this lane does not serve: {why}"));
        let home = crate::cache::service_home().map_err(|e| refuse(e.to_string()))?;
        let (path, host) = match &self.toolchain_host {
            Some((path, host)) => (path.clone(), host.clone()),
            None => (
                std::env::var_os("PATH").unwrap_or_default(),
                crate::cache::fetch_env::rustup_home(&home),
            ),
        };
        let Some(rustup) = crate::cache::fetch_env::find_on_path(&path, "cargo")
            .and_then(|cargo| crate::cache::fetch_env::rustup_proxy(&cargo, &path))
        else {
            // No rustup: no child writes a rustup home.
            return Ok(None);
        };
        match std::fs::symlink_metadata(&dir) {
            Ok(m) => {
                use std::os::unix::fs::MetadataExt as _;
                // SAFETY: geteuid has no preconditions.
                let me = unsafe { libc::geteuid() };
                if !m.is_dir() || m.file_type().is_symlink() || m.uid() != me {
                    return Err(refuse(format!(
                        "its rustup home {} is not a directory of its own",
                        dir.display()
                    )));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir_all(&dir)
                    .map_err(|e| refuse(format!("{}: {e}", dir.display())))?;
            }
            Err(e) => return Err(refuse(format!("{}: {e}", dir.display()))),
        }
        if host
            .as_deref()
            .is_some_and(|h| dir.canonicalize().is_ok_and(|d| d == h))
        {
            return Err(refuse(format!(
                "its rustup home {} is the host's own",
                dir.display()
            )));
        }
        let channel = match &self.rust_default {
            Some(c) if super::toolchain::default_channel_ok(c) => c.clone(),
            Some(c) => {
                return Err(refuse(format!(
                    "[builder] rust_default {:?} is not a channel",
                    crate::redact::single_line(c, 64)
                )));
            }
            None => {
                // The host's own default, read and never written: `RUSTUP_TOOLCHAIN` of
                // this process (where the host is its own), else what its rustup home's
                // settings name.
                let env = self
                    .toolchain_host
                    .is_none()
                    .then(|| std::env::var("RUSTUP_TOOLCHAIN").ok())
                    .flatten()
                    .filter(|t| super::toolchain::toolchain_name_ok(t));
                match (env, host.as_deref()) {
                    (Some(t), _) => t,
                    (None, Some(h)) => super::toolchain::host_default(h).map_err(|why| {
                        refuse(format!(
                            "no toolchain to provision: [builder] rust_default is not set, RUSTUP_TOOLCHAIN is not set, and the host's rustup home {why}"
                        ))
                    })?,
                    (None, None) => {
                        return Err(refuse(
                            "no toolchain to provision: [builder] rust_default is not set, RUSTUP_TOOLCHAIN is not set, and no host rustup home resolves (RUSTUP_HOME, else the home's)"
                                .into(),
                        ));
                    }
                }
            }
        };
        let p = super::toolchain::Provision {
            rustup: &rustup,
            home: &home,
            rustup_home: &dir,
            channel: &channel,
            host: host.as_deref(),
            launcher: &self.launcher,
        };
        super::toolchain::provision_default(&p, cancel)
            .map(Some)
            .map_err(refuse)
    }

    /// The lane's current generation of roots, when recorded.
    pub fn generation(&self) -> Option<u64> {
        self.generation.as_ref().map(|g| g.load(Ordering::SeqCst))
    }

    /// Where job directories are made: `jobs.<n>`, or `jobs` unrecorded.
    pub fn jobs_dir(&self) -> PathBuf {
        match self.generation() {
            Some(n) => self.root.join(format!("jobs.{n}")),
            None => self.root.join("jobs"),
        }
    }

    /// Where the shared clones are: `clone.<n>`, or `clones` unrecorded.
    pub fn clones_dir(&self) -> PathBuf {
        match self.generation() {
            Some(n) => self.root.join(format!("clone.{n}")),
            None => self.root.join("clones"),
        }
    }

    fn clean_generations(
        &self,
        include_current: bool,
        keep: &std::collections::BTreeSet<String>,
    ) -> Result<(), HostError> {
        let current = self.jobs_dir();
        let older = self.older_generations()?;
        // An older generation another process holds (an outgoing builder's, hgl-ai#1122)
        // is left whole until it ends: its slot-backed builds use its clones between their
        // commands (#778 r3 F2). The cleanup is then retried.
        let mut busy = std::collections::BTreeSet::new();
        let mut held = Vec::new();
        for k in older.iter().map(|(_, k, _)| *k).filter(|k| *k > 0) {
            if held.iter().any(|(h, _)| *h == k) || busy.contains(&k) {
                continue;
            }
            let path = generation_lock(&self.root, k);
            match crate::lock::FileLock::try_lock_existing(&path) {
                Ok(Some(l)) => held.push((k, l)),
                Ok(None) if path.exists() => {
                    busy.insert(k);
                }
                Ok(None) => {}
                Err(e) => {
                    return Err(HostError::Failed(format!("{}: {e}", path.display())));
                }
            }
        }
        // The job directories of this generation and older ones but those `keep` names;
        // older generations (and `jobs/` from before them) go as a whole once emptied,
        // and their other roots with them when that generation has no kept job.
        let mut jobs_dirs = Vec::new();
        if include_current {
            jobs_dirs.push((None, current));
        }
        let mut old_roots = Vec::new();
        for (name, k, path) in older {
            if busy.contains(&k) {
                continue;
            }
            if name == "jobs" || name.starts_with("jobs.") {
                jobs_dirs.push((Some(k), path));
            } else {
                old_roots.push((k, name));
            }
        }
        // What cannot be listed or removed stops none of the rest; all are reported.
        let mut unremoved = Unremoved::default();
        let mut kept_old = std::collections::BTreeSet::new();
        for (generation, jobs) in &jobs_dirs {
            if jobs.symlink_metadata().is_ok_and(|m| m.is_symlink()) {
                unremoved.note(self.remove(&jobs.display().to_string()))?;
                continue;
            }
            let rd = match std::fs::read_dir(jobs) {
                Ok(rd) => rd,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    let why = format!("listing {}: {e}", jobs.display());
                    unremoved.note(Err(HostError::Failed(why)))?;
                    // With nothing to keep, an older one goes whole.
                    if let Some(k) = generation {
                        if keep.is_empty() {
                            unremoved.note(self.remove(&jobs.display().to_string()))?;
                        } else {
                            kept_old.insert(*k);
                        }
                    }
                    continue;
                }
            };
            let (mut kept, mut stuck) = (false, false);
            for entry in rd {
                let e = match entry {
                    Ok(e) => e,
                    Err(error) => {
                        kept = true;
                        unremoved.note(Err(HostError::Failed(format!(
                            "listing {}: {error}",
                            jobs.display()
                        ))))?;
                        continue;
                    }
                };
                if keep.contains(&*e.file_name().to_string_lossy()) {
                    kept = true;
                    continue;
                }
                stuck |= !unremoved.note(self.remove(&e.path().display().to_string()))?;
            }
            if let Some(k) = generation {
                if kept {
                    kept_old.insert(*k);
                } else if !stuck {
                    unremoved.note(self.remove(&jobs.display().to_string()))?;
                }
            }
        }
        // Remove through directory handles even when a fetch changed modes.
        for (k, name) in old_roots {
            if !kept_old.contains(&k) {
                unremoved.note(remove_root(&self.root, &name))?;
            }
        }
        for (k, hold) in held {
            if !kept_old.contains(&k) {
                // Still held: nobody else has it open.
                let _ = std::fs::remove_file(generation_lock(&self.root, k));
            }
            drop(hold);
        }
        // Worktrees of removed job directories, under each clone's lock: a cleanup retried
        // beside this process's builds (hgl-ai#1250) must not prune while a checkout adds a
        // worktree, or the prune removes the empty `worktrees` directory under the add
        // (hgl-ai#1530: "git worktree add: fatal: Invalid path '<clone>/worktrees'"). A clone
        // in use is skipped; its checkout or removal prunes under the lock.
        if include_current && let Ok(rd) = std::fs::read_dir(self.clones_dir()) {
            for e in rd
                .flatten()
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            {
                let clone = e.path().display().to_string();
                if let Some(_guard) = unremoved.take(self.try_lock_clone(&clone))?.flatten() {
                    let _ = self.git(&clone, &["worktree", "prune"]);
                }
            }
        }
        if include_current && let Some(k) = busy.first() {
            unremoved.note(Err(HostError::Failed(format!(
                "generation {k} of this builder's roots is still used by another builder process; it is removed once that ends"
            ))))?;
        }
        unremoved.into_result()
    }

    /// The root directories of generations older than the current one, and of the layout
    /// before them: `jobs.<k>`, `clone.<k>`, `fetch.<k>`, `toolchain.<k>`,
    /// `stepcache.<k>`, `sources.<k>` and `jobs` (not `clones`, which `build shell` uses). Never a newer one: a former holder that survives its takeover never reaches
    /// its successor's roots.
    fn older_generations(&self) -> Result<Vec<(String, u64, PathBuf)>, HostError> {
        let Some(current) = self.generation() else {
            return Ok(Vec::new());
        };
        let rd = match std::fs::read_dir(&self.root) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => {
                return Err(HostError::Failed(format!(
                    "listing {}: {e}",
                    self.root.display()
                )));
            }
        };
        let older = |name: &str, prefix: &str| {
            name.strip_prefix(prefix)
                .filter(|n| n.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|n| n.parse::<u64>().ok())
                .filter(|k| *k < current)
        };
        Ok(rd
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().into_string().ok()?;
                let lane_root = [
                    "jobs.",
                    "clone.",
                    "fetch.",
                    "toolchain.",
                    "stepcache.",
                    "sources.",
                ]
                .iter()
                .find_map(|kind| older(&name, kind));
                // `jobs/`, from before generations, is generation 0.
                let k = if name == "jobs" { Some(0) } else { lane_root };
                k.map(|k| (name, k, e.path()))
            })
            .collect())
    }

    /// Whether a command with these roots, `None` for unknown ones, may write in a root of
    /// the current generation.
    fn may_write(&self, roots: &Option<Vec<String>>) -> bool {
        let Some(roots) = roots else {
            return true;
        };
        let mut current = vec![self.jobs_dir(), self.clones_dir(), self.cargo_cache_dir()];
        current.extend(
            ["fetch", "toolchain", "stepcache", "sources"]
                .iter()
                .filter_map(|k| self.generation_dir(k)),
        );
        roots.iter().any(|r| {
            let r = Path::new(r);
            current.iter().any(|c| r.starts_with(c) || c.starts_with(r))
        })
    }

    /// What a Git command may write: the clones, and the job directories and build slots
    /// its worktrees are in.
    fn git_roots(&self) -> [PathBuf; 3] {
        [self.clones_dir(), self.jobs_dir(), self.cargo_cache_dir()]
    }

    /// Podman writes under `XDG_RUNTIME_DIR` before any command, which a seat's turn
    /// sandbox holds read-only: ask it for anything, and report its last error line.
    /// Scheduling waits for the answer, so it has `limit` and ends with the build.
    fn podman_blocked(
        &self,
        podman: &Path,
        limit: Duration,
        log: &Path,
        cancel: &Cancel,
    ) -> Option<String> {
        let mut cmd = Command::new(podman);
        cmd.args(["info", "--format", "{{.Host.Arch}}"]);
        let spec = CapSpec::new(PODMAN_PROBE_MEM)
            .with_time(limit)
            .with_address_limit(false);
        let run = match self.launcher.start("tool", &[], &[]) {
            Ok(launch) => launch.run(&cmd, spec, log, cancel),
            Err(e) => StepRun {
                error: Some(e.to_string()),
                ..StepRun::default()
            },
        };
        let why = if let Some(limit_reached) = run.limit {
            format!(
                "reached its {limit_reached} limit ({} allowed)",
                crate::cap::format_duration(limit)
            )
        } else if let Some(error) = run.error {
            error
        } else if run.exit == Some(0) && !run.stopped {
            return None;
        } else {
            std::fs::read(log)
                .ok()
                .and_then(|bytes| {
                    String::from_utf8_lossy(&bytes)
                        .lines()
                        .rfind(|l| !l.trim().is_empty())
                        .map(|l| l.trim().to_string())
                })
                .unwrap_or_else(|| format!("exit {:?}", run.exit))
        };
        Some(format!(
            "`podman info` failed here ({why}); run this step on a builder \
             (`build run --platform linux`)"
        ))
    }

    /// As `crate::git::Git` runs it: its program and environment, none of the
    /// caller's repository variables, no prompt, the C locale.
    fn git_command(&self, cwd: &Path, args: &[&str]) -> Command {
        let mut cmd = Command::new(&self.git.program);
        cmd.args(args)
            .current_dir(cwd)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_COMMON_DIR")
            .envs(self.git.env.iter().map(|(k, v)| (k, v)))
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_OBJECT_DIRECTORY")
            .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
            .env_remove("GIT_AUTHOR_NAME")
            .env_remove("GIT_AUTHOR_EMAIL")
            .env_remove("GIT_COMMITTER_NAME")
            .env_remove("GIT_COMMITTER_EMAIL")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("LC_ALL", "C");
        cmd
    }

    /// The lane's own clones and worktrees are written, and so is a bare repository that
    /// a caller prepares. Tree's checkouts are only read, with the clone they share.
    fn capture_git(
        &self,
        cmd: &Command,
        lines: Option<super::Lines<'_>>,
    ) -> std::io::Result<std::process::Output> {
        let cwd = cmd.get_current_dir().unwrap_or(Path::new("."));
        let mut writable = self.git_roots().to_vec();
        let mut readable = Vec::new();
        if writable.iter().any(|root| cwd.starts_with(root)) {
            writable.retain(|root| root.is_dir());
        } else if cwd.join(".git").symlink_metadata().is_ok() {
            writable.clear();
            readable = tree::checkout_reads(cwd)?;
        } else {
            writable = vec![cwd.to_owned()];
        }
        let mut launch = self
            .launcher
            .start("git", &paths(&writable), &paths(&readable))?;
        if let Some(lines) = lines {
            launch = launch.with_input(lines);
        }
        launch.capture(cmd)
    }

    /// What a step may write and what else it may read. It reads its source and the
    /// shared clone: a change to either would reach later steps and other builds. Never
    /// grant it its logs or the rest of the task place.
    fn step_roots(
        &self,
        ws: &Workspace,
        step: &StepSpec,
    ) -> std::io::Result<(Vec<PathBuf>, Vec<PathBuf>)> {
        let mut readable = tree::checkout_reads(Path::new(&ws.src))?;
        self.grant_step_paths(ws, step.cargo.as_ref(), |path, write| {
            if !write {
                readable.push(path.canonicalize()?);
            }
            Ok(())
        })?;
        // A lost seed must leave ccache free to miss and compile normally.
        readable.extend(step.cxx_seed.iter().filter(|p| p.is_dir()).cloned());
        readable.extend(self.toolchain_dir().filter(|p| p.is_dir()));
        readable.extend(self.programs.iter().flat_map(|p| super::program_dirs(p)));
        let judge = Path::new(&ws.tmp).join(super::JUDGE_DIR);
        if judge.is_dir() {
            readable.push(judge.canonicalize()?);
        }
        readable.extend(
            self.apple()
                .map_err(std::io::Error::other)?
                .map(|tools| tools.root),
        );
        let mut roots = vec![PathBuf::from(&ws.build)];
        if let Some(path) = &step.scratch {
            let scratch = Path::new(path);
            if scratch.parent() != Some(Path::new(&ws.tmp).canonicalize()?.as_path())
                || !scratch.symlink_metadata()?.is_dir()
            {
                return Err(std::io::Error::other("invalid step scratch"));
            }
            roots.push(scratch.into());
        }
        let cargo = step.cargo.as_ref();
        match cargo {
            Some(CargoPaths::BuilderLease(slot)) => {
                if slot.parent() != Some(self.cargo_cache_dir().as_path())
                    || !slot.symlink_metadata()?.is_dir()
                {
                    return Err(std::io::Error::other("unexpected Cargo lease directory"));
                }
                roots.push(slot.clone());
            }
            Some(CargoPaths::Task { home }) => roots.push(home.clone()),
            None => {}
        }
        if self.platform == Platform::Macos && self.require_seatbelt {
            let paths = self.seatbelt_roots(&crate::cache::service_home()?);
            let home = step_cargo_home(&paths.cache, cargo);
            if !roots.contains(&home) {
                roots.push(home)
            }
            // The fetch's downloads (hgl-ai#559 A6): the step's Cargo home links to
            // them. Not its `runs/`, which hold other builds' staged checkouts.
            let fetched = match self.apart(ws) {
                Some(own) => crate::cache::fetch_layout_at(&own.join("fetch"))?,
                None => crate::cache::fetch_layout_at(&paths.fetch)?,
            };
            readable.extend([fetched.cargo, fetched.npm, fetched.sources]);
        }
        for root in &roots {
            if root.is_symlink() {
                return Err(std::io::Error::other("symlink in writable paths"));
            }
        }
        readable.sort();
        readable.dedup();
        Ok((roots, readable))
    }

    /// Run a step's `cmd`, recorded, with its log as stdout and stderr.
    fn run_step_cmd(
        &self,
        ws: &Workspace,
        step: &StepSpec,
        cmd: impl FnOnce(&mut super::launch::Launch) -> std::io::Result<Command>,
        spec: CapSpec,
        log: &Path,
        cancel: &Cancel,
    ) -> std::io::Result<StepRun> {
        let (roots, readable) = self.step_roots(ws, step)?;
        let mut launch = self
            .launcher
            .start("step", &paths(&roots), &paths(&readable))?;
        launch.step_temp(Path::new(&ws.tmp))?;
        launch.admitted(step.slice.clone());
        let cmd = cmd(&mut launch)?;
        let run = if self.platform == Platform::Macos || ws.job.is_some() {
            launch.run_whole(&cmd, spec, log, cancel)
        } else {
            launch.run(&cmd, spec, log, cancel)
        };
        if run.launched.is_some()
            && let Some(dir) = ws.job.as_deref().map(Path::new)
            && Path::new(&ws.build) == dir.join("build").as_path()
            && let Some(roots) = self.build_roots()
            && let Err(e) = roots.record(dir)
        {
            tracing::warn!(%e, "could not record the build slot's roots");
        }
        Ok(run)
    }

    fn profiled_step(
        &self,
        ws: &Workspace,
        step: &StepSpec,
        log: &Path,
        cancel: &Cancel,
        cap: CapSpec,
    ) -> std::io::Result<StepRun> {
        let work = Path::new(ws.job.as_ref().unwrap_or(&ws.src));
        let home = crate::cache::service_home()?;
        let roots = self.seatbelt_roots(&home);
        let cargo = step_cargo_home(&roots.cache, step.cargo.as_ref());
        let mut paths = vec![
            ("HOME".into(), home.into_os_string()),
            ("CARGO_HOME".into(), cargo.into_os_string()),
        ];
        if let Some(dir) = roots.rustup_home {
            paths.push(("RUSTUP_HOME".into(), dir.into_os_string()));
        }
        let tmp = step.scratch.as_deref().unwrap_or(&ws.tmp);
        paths.extend(["TMPDIR", "TMP", "TEMP"].map(|key| (key.into(), tmp.into())));
        let src = Path::new(&ws.src).canonicalize()?;
        let cwd = src.join(&step.cwd).canonicalize()?;
        if !cwd.starts_with(&src) || !src.starts_with(work.canonicalize()?) {
            return Err(std::io::Error::other("step cwd outside checkout"));
        }
        let apple = self.apple().map_err(std::io::Error::other)?;
        // Recipe variables reach only env inside the sandbox, never the launcher
        // or dynamic loader. Drop the daemon's credentials before starting sh.
        let command = |launch: &mut super::launch::Launch| {
            let mut cmd = Command::new("/usr/bin/env");
            step_environment(&mut cmd, step, &paths, launch.nonce(), apple.as_ref())?;
            cmd.current_dir(cwd);
            Ok(cmd)
        };
        let mut result = self.run_step_cmd(ws, step, command, cap, log, cancel)?;
        if result.exit != Some(0)
            && result.error.is_none()
            && result.limit.is_none()
            && !result.stopped
        {
            let tail = diagnostic_tail(log);
            result.error = Some(if cargo_fetch_unavailable(&tail) {
                crate::store::CARGO_CACHE_MISS.to_owned()
            } else {
                step_diagnostic(&tail)
            });
        }
        Ok(result)
    }

    fn grant_step_paths(
        &self,
        ws: &Workspace,
        cargo: Option<&CargoPaths>,
        mut grant: impl FnMut(&Path, bool) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        if ws.job.is_none() {
            std::fs::create_dir_all(&ws.build)?;
            grant(Path::new(&ws.build), true)?;
        }
        // Steps each get fresh scratch below ws.tmp. The mirrors live beside
        // that scratch, so grant just their directory read-only.
        let mirrors = PathBuf::from(ws.git_dependency_dir());
        if mirrors.try_exists()? {
            grant(&mirrors, false)?;
        }
        if let Some(clone) = &ws.clone {
            grant(Path::new(clone), false)?;
        }
        match cargo {
            Some(CargoPaths::BuilderLease(slot)) => {
                if slot.parent() != Some(self.cargo_cache_dir().as_path()) {
                    return Err(std::io::Error::other("unexpected Cargo lease directory"));
                }
                std::fs::create_dir_all(slot)?;
                grant(slot, true)?;
            }
            Some(CargoPaths::Task { home }) => grant(home, true)?,
            None => {}
        }
        self.grant_sdks(|path| grant(path, false))?;
        Ok(())
    }

    // Return the same inventory that selected the grants. The parent
    // directory can contain incomplete installations and private locks.
    fn grant_sdks(
        &self,
        mut grant: impl FnMut(&Path) -> std::io::Result<()>,
    ) -> std::io::Result<Option<BTreeMap<String, String>>> {
        let mut commits = None;
        if let Some(cache) = hgraph_sdk::Cache::configured(self)
            && let Some(inventory) = cache.inventory()
        {
            if !inventory.is_empty() || cache.deps_ready() {
                grant(&cache.deps)?;
            }
            for tag in inventory.keys() {
                grant(&cache.sdk(tag))?;
            }
            commits = Some(inventory);
        }
        for sdk in self
            .sdk
            .keys()
            .filter(|key| {
                key.as_str() != "hgraph-sdks"
                    && (!self.sdk.contains_key("hgraph-sdks") || key.as_str() != "hgraph-deps")
            })
            .filter_map(|k| self.sdk(k))
        {
            if Path::new(&sdk).try_exists()? {
                grant(Path::new(&sdk))?;
            }
        }
        Ok(commits)
    }

    fn cargo_cache_dir(&self) -> PathBuf {
        self.root.join("cargo-cache").join(self.platform.as_str())
    }

    /// How this host's macOS steps for `ws` run.
    fn mac_mode(&self, ws: &Workspace) -> std::io::Result<MacStepMode> {
        let foreground = ws.job.is_none() && !self.require_seatbelt;
        let needs_profile = crate::cache::needs_profile(self.require_seatbelt)?;
        MacStepMode::select(needs_profile, foreground, || Ok(false))
    }

    /// Install a checkout pin before entering a profile with read-only Rustup grants.
    fn provision_rust<'a>(
        &self,
        paths: &'a super::fetch::Paths,
        cargo: Option<&Path>,
        home: &Path,
        path: &std::ffi::OsStr,
        log_dir: &Path,
        cancel: &Cancel,
    ) -> Result<&'a Path, String> {
        use super::toolchain;
        // A lane's own rustup home holds its lock: a new root, a new lock (BUILD-19).
        let lock = match self.toolchain_dir() {
            Some(dir) => dir.join(toolchain::INSTALL_LOCK),
            // Of the account's cache, also for a build with a fetch cache of its own.
            None => self.fetch_layout()?.root.join("rustup-toolchain.lock"),
        };
        let src = toolchain::pin_dir(&paths.src, &paths.checkout);
        let selection = toolchain::Ensure {
            src,
            cargo,
            home,
            rustup_home: paths.rust.rustup_home.as_deref(),
            path,
            root: &paths.layout.root,
            lock: &lock,
            log_dir,
            launcher: &self.launcher,
        };
        toolchain::ensure(&selection, cancel)?;
        Ok(src)
    }

    /// The fetch phase of profiled steps (hgl-ai#555, #559 invariants A): every fetcher
    /// a child under the fetch profile in a fresh run directory, the directories steps
    /// link to made the same way, then the steps' Cargo home linked to them. Other modes
    /// have the network they need.
    pub(crate) fn profiled_fetch(
        &self,
        ws: &Workspace,
        dir: &str,
        cargo: Option<&CargoPaths>,
        inputs: FetchInputs<'_>,
        log_dir: &Path,
        cancel: &Cancel,
    ) -> Result<Vec<(String, String)>, String> {
        let home = crate::cache::service_home().map_err(|e| e.to_string())?;
        let roots = self.seatbelt_roots(&home);
        let layout = match self.apart(ws) {
            Some(own) => crate::cache::fetch_layout_at(&own.join("fetch"))
                .map_err(|e| format!("the build's own fetch cache: {e}"))?,
            None => self.fetch_layout()?,
        };
        // The fetch profile grants the resolved checkout. Cargo's manifest path
        // must name the same tree without traversing an alias such as /tmp.
        let resolve = |path: &Path| {
            path.canonicalize()
                .map_err(|e| format!("resolving the fetch checkout: {e}"))
        };
        let checkout = resolve(Path::new(&ws.src))?;
        let src = resolve(&checkout.join(dir))?;
        if !src.starts_with(&checkout) {
            return Err("the unit is outside the checkout".into());
        }
        let tools = super::fetch::Tools {
            cargo: find_on_path("cargo"),
            npm: find_on_path("npm"),
        };
        let path = std::env::var_os("PATH").unwrap_or_default();
        // Resolved once, outside the profile, from a directory with no toolchain file
        // (hgl-ai#611), where a Cargo fetch is planned; a rustup proxy without a default
        // stops here, named. Every fetch launch grants this one rustup home and its
        // children name it (hgl-ai#617).
        let mut paths = super::fetch::Paths {
            checkout: checkout.clone(),
            src,
            layout: layout.clone(),
            rust: crate::cache::fetch_env::Rust {
                rustup_home: roots.rustup_home,
                toolchain: None,
            },
        };
        self.provision_rust(
            &paths,
            tools.cargo.as_deref(),
            &home,
            &path,
            log_dir,
            cancel,
        )?;
        let fetches = super::fetch::plan(&paths, &tools, inputs.steps, log_dir)?;
        if let Some(super::fetch::Tool::Cargo(cargo, _)) = fetches.first().map(|f| &f.tool) {
            paths.rust = crate::cache::fetch_env::resolve_rust(
                &home,
                paths.rust.rustup_home.take(),
                cargo,
                &path,
                &layout.root,
                crate::cache::fetch_env::RESOLVE_LIMIT,
            )
            .map_err(|e| format!("cargo: {e}"))?;
        }
        // A fresh fetch profile for every child, scoped to its run directory; its
        // scratch is kept and goes with the run directory (A3).
        let mut runner = |cmd: &Command, log: &Path, run: &Path| {
            let fetch = FetchChild {
                home: &home,
                checkout: &checkout,
                layout: &layout,
                run,
                rustup_home: paths.rust.rustup_home.as_deref(),
                cargo: tools.cargo.as_deref(),
            };
            self.fetch_child(&fetch, cmd, log, cancel)
        };
        let mut runs = super::fetch::LayoutRuns(&layout);
        if !fetches.is_empty() {
            tracing::info!(
                what = ?fetches.iter().map(|f| f.what.as_str()).collect::<Vec<_>>(),
                "fetching dependencies under the fetch profile"
            );
            super::fetch::run(fetches, &paths, &mut runs, log_dir, cancel, &mut runner)?;
        }
        super::fetch::prepare_shared(&paths, &mut runs, log_dir, &mut runner)?;
        let step_home = step_cargo_home(&roots.cache, cargo);
        super::fetch::link_step_cargo_home(&step_home, &layout.cargo)?;
        self.profiled_sources(ws, &layout, inputs.sources, log_dir, cancel)
    }

    fn profiled_sources(
        &self,
        ws: &Workspace,
        layout: &crate::cache::FetchLayout,
        sources: &[crate::recipe::Source],
        log_dir: &Path,
        cancel: &Cancel,
    ) -> Result<Vec<(String, String)>, String> {
        if sources.is_empty() {
            return Ok(Vec::new());
        }
        let mut runs = super::fetch::LayoutRuns(layout);
        // Recipe sources (hgl-ai#636): each child under a fetch profile that grants
        // only its run directory, the download with network and the extraction without.
        let tools = super::source::Tools {
            curl: "/usr/bin/curl".into(),
            tar: "/usr/bin/tar".into(),
            profiled: true,
            limits: self
                .operating
                .read()
                .source
                .unwrap_or(super::source::LIMITS),
        };
        let mut source_runner = |cmd: &Command, log: &Path, run: &Path, phase| {
            let network = phase == super::source::Phase::Download;
            match self
                .launcher
                .start(if network { "fetch" } else { "source" }, &[run], &[])
            {
                Ok(recorded) => {
                    super::source::run_child(recorded, cmd, fetch_cap(), (log, run), phase, cancel)
                }
                Err(e) => StepRun {
                    error: Some(format!("Seatbelt fetch: {e}")),
                    ..StepRun::default()
                },
            }
        };
        let staging = super::source::staging(&layout.sources, cancel)?;
        let staged = super::source::stage(
            sources,
            &super::source::Store::Shared(&layout.sources),
            &tools,
            &mut runs,
            log_dir,
            cancel,
            &mut source_runner,
        )
        .and_then(|env| {
            let readers = super::source::readers(&layout.sources, sources, cancel)?;
            let trims = self.apart(ws).is_none();
            let trim = trims.then(|| (layout.sources.clone(), cancel.clone()));
            self.keep_sources(ws, readers, trim);
            Ok(env)
        });
        drop(staging);
        self.reclaim_sources(&layout.sources, cancel);
        if cancel.is_cancelled() {
            return Err("stopped".into());
        }
        staged
    }

    /// One fetch child (`cmd`, a fetcher) under a fresh fetch profile scoped to its run
    /// directory, recorded with what it writes: the fetch cache's `cargo/` and `npm/`, and
    /// its run directory. Its scratch is kept and goes with the run directory (A3).
    pub(crate) fn fetch_child(
        &self,
        f: &FetchChild<'_>,
        cmd: &Command,
        log: &Path,
        cancel: &Cancel,
    ) -> StepRun {
        let roots = [f.layout.cargo.as_path(), f.layout.npm.as_path(), f.run];
        let readable = f.readable(&std::env::var_os("PATH").unwrap_or_default());
        match self.launcher.start("fetch", &roots, &paths(&readable)) {
            Ok(recorded) => recorded.run_piped(cmd, fetch_cap(), log, cancel),
            Err(e) => StepRun {
                error: Some(format!("Seatbelt fetch: {e}")),
                ..StepRun::default()
            },
        }
    }

    /// Where the build of `ws` keeps its downloads, if it shares none.
    fn apart(&self, ws: &Workspace) -> Option<PathBuf> {
        let apart = self.apart.lock().unwrap_or_else(|e| e.into_inner());
        let build = Path::new(&ws.build);
        apart
            .contains(&ws.build)
            .then(|| build.canonicalize().unwrap_or_else(|_| build.into()))
            .map(|build| build.join("downloads"))
    }

    /// The lane's fetch layout: its own `fetch.<n>`, else the account's.
    pub(crate) fn fetch_layout(&self) -> Result<crate::cache::FetchLayout, String> {
        let home = crate::cache::service_home().map_err(|e| e.to_string())?;
        crate::cache::fetch_layout_at(&self.seatbelt_roots(&home).fetch)
            .map_err(|e| format!("the fetch cache: {e}"))
    }

    /// Recipe sources (hgl-ai#636) where steps run unconfined: the same staging, its
    /// children unconfined. A step could change a shared tree, so the verified archives
    /// are cached under `<root>/sources/` and each build extracts its own copy into a
    /// directory per source that it claims in `<build>/hgl-ai-sources/`, kept until its
    /// cleanup.
    fn plain_sources(
        &self,
        ws: &Workspace,
        sources: &[crate::recipe::Source],
        log_dir: &Path,
        cancel: &Cancel,
    ) -> Result<Vec<(String, String)>, String> {
        if sources.is_empty() {
            return Ok(Vec::new());
        }
        let tools = super::source::Tools {
            curl: find_on_path("curl").ok_or("sources: curl is not on PATH")?,
            tar: find_on_path("tar").ok_or("sources: tar is not on PATH")?,
            profiled: false,
            limits: self
                .operating
                .read()
                .source
                .unwrap_or(super::source::LIMITS),
        };
        let kept = self.apart(ws).unwrap_or_else(|| self.sources_dir());
        let archives = super::source::archive_dir(&kept)?;
        let base = Path::new(&ws.build).join("hgl-ai-sources");
        let mut runner = |cmd: &Command, log: &Path, run: &Path, phase| match self.launcher.start(
            if phase == super::source::Phase::Download {
                "fetch"
            } else {
                "source"
            },
            &[run],
            &[],
        ) {
            Ok(recorded) => {
                super::source::run_child(recorded, cmd, fetch_cap(), (log, run), phase, cancel)
            }
            Err(e) => StepRun {
                error: Some(format!("recording a source command: {e}")),
                ..StepRun::default()
            },
        };
        let staging = super::source::staging(&archives, cancel)?;
        let mut holds = Vec::new();
        let staged = super::source::per_digest(sources, log_dir, |source| {
            // One directory per digest keeps the path independent of other pins.
            let claim = super::source::claim(&base, &source.sha256, cancel)?;
            let staged = super::source::stage(
                std::slice::from_ref(source),
                &super::source::Store::PerBuild {
                    archives: &archives,
                    out: &claim.dir,
                },
                &tools,
                &mut super::source::PlainRuns(claim.runs.clone()),
                log_dir,
                cancel,
                &mut runner,
            )?;
            holds.push(claim.hold);
            Ok(staged)
        });
        drop(staging);
        self.reclaim_sources(&archives, cancel);
        if cancel.is_cancelled() {
            return Err("stopped".into());
        }
        let staged = staged?;
        self.keep_sources(ws, holds, None);
        Ok(staged)
    }

    fn keep_sources(
        &self,
        ws: &Workspace,
        holds: Vec<super::source::Hold>,
        shared: Option<(PathBuf, Cancel)>,
    ) {
        self.source_holds
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(SourceUse {
                build: ws.build.clone(),
                tmp: ws.tmp.clone(),
                _holds: holds,
                shared,
            });
    }

    /// Release the SDK's claims before step staging, and step claims at cleanup.
    fn release_sources(&self, ws: &Workspace) {
        let mut shared = None;
        self.source_holds
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|usage| {
                if usage.build != ws.build || usage.tmp != ws.tmp {
                    return true;
                }
                if usage.shared.is_some() {
                    shared.clone_from(&usage.shared);
                }
                false
            });
        if let Some((path, cancel)) = shared {
            self.reclaim_sources(&path, &cancel.for_worker(&super::build_stop().stop));
        }
    }

    /// A cancelled last reader must leave a trim for the periodic sweep.
    pub(crate) fn reclaim_sources(&self, path: &Path, cancel: &Cancel) {
        let budget = self
            .operating
            .read()
            .source_cache_bytes
            .unwrap_or(self.source_cache_bytes);
        if let Err(error) = super::source::trim(path, budget, cancel) {
            if cancel.is_cancelled() {
                self.deferred_trims
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(path.to_owned());
            } else {
                tracing::warn!(%error, "could not trim source cache");
            }
        }
    }
}

fn paths(roots: &[PathBuf]) -> Vec<&Path> {
    roots.iter().map(PathBuf::as_path).collect()
}

/// What a profiled fetch child runs in: the builder's home, the checkout, the fetch
/// layout, the child's run directory, the rustup home it names, and the builder's `cargo`.
pub struct FetchChild<'a> {
    pub home: &'a Path,
    pub checkout: &'a Path,
    pub layout: &'a crate::cache::FetchLayout,
    pub run: &'a Path,
    pub rustup_home: Option<&'a Path>,
    pub cargo: Option<&'a Path>,
}

impl FetchChild<'_> {
    /// The whole checkout, as a unit's manifest names packages beside the unit (cap hides
    /// every `.git` in it), npm's configuration, and rustup with its toolchains, or the
    /// plain Rust that Cargo is of (hgl-ai#4539). `path` is the builder's `PATH`.
    fn readable(&self, path: &std::ffi::OsStr) -> Vec<PathBuf> {
        let rust = self
            .cargo
            .filter(|cargo| crate::cache::fetch_env::rustup_proxy(cargo, path).is_none())
            .map(|cargo| super::toolchain::distribution(cargo, self.home))
            .unwrap_or_default();
        let more = [
            self.layout.npm_globalconfig.parent().map(Path::to_owned),
            self.rustup_home.map(Path::to_owned),
            Some(self.home.join(".cargo/bin")),
        ];
        let more = more.into_iter().flatten().chain(rust);
        std::iter::once(self.checkout.to_owned())
            .chain(more.filter(|p| p.is_dir()))
            .collect()
    }
}

/// The Cargo home a profiled step uses: the task's, else the builder cache's.
fn step_cargo_home(cache: &Path, cargo: Option<&CargoPaths>) -> PathBuf {
    match cargo {
        Some(CargoPaths::Task { home, .. }) => home.clone(),
        _ => cache.join("cargo"),
    }
}

/// A fetch's memory and time.
fn fetch_cap() -> CapSpec {
    CapSpec::new(8 << 30).with_time(Duration::from_secs(30 * 60))
}

#[derive(Debug, PartialEq, Eq)]
enum MacStepMode {
    MultiUser,
    Inherited,
    ConsoleUser,
}

impl MacStepMode {
    fn select(
        needs_profile: bool,
        foreground: bool,
        is_console_developer: impl FnOnce() -> std::io::Result<bool>,
    ) -> std::io::Result<Self> {
        if !needs_profile {
            return Ok(Self::Inherited);
        }
        if foreground && is_console_developer()? {
            return Ok(Self::ConsoleUser);
        }
        Ok(Self::MultiUser)
    }

    fn label(&self) -> &'static str {
        match self {
            Self::MultiUser => "multi-user builder-step profile",
            Self::Inherited => "inherited Seatbelt profile",
            Self::ConsoleUser => "unconfined console-user foreground build",
        }
    }
}

fn task_environment(step: &StepSpec) -> Vec<(String, String)> {
    match &step.cargo {
        Some(CargoPaths::Task { home }) => vec![("CARGO_HOME".into(), home.display().to_string())],
        _ => Vec::new(),
    }
}

/// Recipe variables are passed after env -i, never to sandbox-exec or its loader.
fn step_environment(
    cmd: &mut Command,
    step: &StepSpec,
    paths: &[(std::ffi::OsString, std::ffi::OsString)],
    nonce: Option<&str>,
    apple: Option<&crate::cache::apple::Tools>,
) -> std::io::Result<()> {
    shell_environment(
        cmd,
        &step.script,
        &step.env,
        paths,
        nonce,
        apple,
        task_environment(step),
    )
}

pub(super) fn shell_environment(
    cmd: &mut Command,
    script: &str,
    env: &[(String, String)],
    paths: &[(std::ffi::OsString, std::ffi::OsString)],
    nonce: Option<&str>,
    apple: Option<&crate::cache::apple::Tools>,
    task: Vec<(String, String)>,
) -> std::io::Result<()> {
    cmd.arg("-i");
    // The recorded command's nonce reaches the step's processes (BUILD-19).
    if let Some(nonce) = nonce {
        cmd.arg(format!("{}={nonce}", crate::container::NONCE_ENV));
    }
    for name in ["PATH", "LANG", "LC_ALL", "DEVELOPER_DIR"] {
        if let Some(mut val) = std::env::var_os(name) {
            if name == "PATH"
                && let Some(tools) = apple
            {
                val = tools.path(&val).map_err(std::io::Error::other)?;
            }
            let mut pair = std::ffi::OsString::from(format!("{name}="));
            pair.push(val);
            cmd.arg(pair);
        }
    }
    if let Some(tools) = apple {
        let mut pair = std::ffi::OsString::from("SDKROOT=");
        pair.push(&tools.sdk);
        cmd.arg(pair);
    }
    // The account's file is in its home, which a step cannot read, and Git stops at
    // one it cannot read. It can also hold credentials. A recipe can name its own.
    cmd.arg(NO_GIT_CONFIG);
    for (key, value) in env {
        if key.is_empty() || key.starts_with('-') || key.contains('=') {
            return Err(std::io::Error::other("invalid recipe environment name"));
        }
        cmd.arg(format!("{key}={value}"));
    }
    for (key, val) in paths {
        let mut pair = key.clone();
        pair.push("=");
        pair.push(val);
        cmd.arg(pair);
    }
    // Task paths were selected by the supervisor and are shared across step modes.
    for (key, value) in task {
        cmd.arg(format!("{key}={value}"));
    }
    cmd.args(["/bin/sh", "-c", script]);
    Ok(())
}

/// Set for every step, before the recipe's own variables.
pub(super) const NO_GIT_CONFIG: &str = "GIT_CONFIG_GLOBAL=/dev/null";

fn inherited_step(
    step: &StepSpec,
    cwd: &Path,
    tmp: &Path,
    nonce: Option<&str>,
    rustup_home: Option<&Path>,
    apple: Option<&crate::cache::apple::Tools>,
) -> std::io::Result<Command> {
    let mut paths = ["HOME", "CARGO_HOME", "RUSTUP_HOME"]
        .into_iter()
        .filter_map(|key| std::env::var_os(key).map(|val| (key.into(), val)))
        .collect::<Vec<_>>();
    if let Some(dir) = rustup_home {
        // The lane's own (BUILD-19), never the account's.
        paths.retain(|(k, _)| k != "RUSTUP_HOME");
        paths.push(("RUSTUP_HOME".into(), dir.as_os_str().to_owned()));
    }
    paths.extend(["TMPDIR", "TMP", "TEMP"].map(|key| (key.into(), tmp.as_os_str().to_owned())));
    let mut cmd = Command::new("/usr/bin/env");
    step_environment(&mut cmd, step, &paths, nonce, apple)?;
    cmd.current_dir(cwd);
    Ok(cmd)
}

fn direct_step(ws: &Workspace, step: &StepSpec) -> Command {
    let mut cmd = Command::new("/bin/sh");
    if step.env.iter().any(|(k, _)| k == ccache::TOOL_ENV) {
        ccache::clear_inherited(&mut cmd);
    }
    // The builder's own environment gives a step no compiler wrapper: its server
    // would run what the step names outside the sandbox (hgl-ai#3101).
    for key in crate::cache::RUST_WRAPPERS {
        cmd.env_remove(key);
    }
    for (key, _) in std::env::vars_os() {
        if key.to_str().is_some_and(crate::cache::sets_rust_wrapper) {
            cmd.env_remove(key);
        }
    }
    if ws.job.is_some() {
        // An old service drop-in can pin a different release. Match the
        // env -i launchers and accept only the job's explicit values.
        cmd.env_remove("HGL_HGRAPH_SDK")
            .env_remove("HGL_HGRAPH_DEPS")
            .env_remove("HGL_AI_HGRAPH_TAG");
    }
    cmd.arg("-c")
        .arg(&step.script)
        .current_dir(Path::new(&ws.src).join(&step.cwd))
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .envs(step.env.iter().map(|(key, value)| (key, value)))
        .envs(task_environment(step));
    let tmp = step.scratch.as_deref().unwrap_or(&ws.tmp);
    cmd.envs(["TMPDIR", "TMP", "TEMP"].map(|key| (key, tmp)));
    cmd
}

/// Pin the root and each directory before enumerating or opening an artifact.
/// Publish only a complete regular file. Replacing a destination name atomically also
/// avoids following a pre-existing destination symlink.
/// Whether the host failed, and not what the step left there.
fn host_fault(e: &std::io::Error) -> bool {
    e.raw_os_error().is_some_and(|code| {
        ![
            libc::ENOENT,
            libc::ENOTDIR,
            libc::ELOOP,
            libc::EACCES,
            libc::EPERM,
            // A socket.
            libc::ENXIO,
            libc::EOPNOTSUPP,
        ]
        .contains(&code)
    })
}

/// `None`: the file grew over `budget` meanwhile. An error is a fault of the host, as the
/// file is open already.
fn copy_artifact(
    file: &std::fs::File,
    meta: &std::fs::Metadata,
    dest: &Path,
    to: &Path,
    budget: u64,
) -> std::io::Result<Option<u64>> {
    use std::{io::Read as _, os::unix::fs::PermissionsExt};
    std::fs::create_dir_all(dest)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dest)?;
    let bytes = std::io::copy(&mut file.take(budget.saturating_add(1)), &mut tmp)?;
    if bytes > budget {
        return Ok(None);
    }
    let permissions = std::fs::Permissions::from_mode(meta.permissions().mode() & 0o777);
    tmp.as_file().set_permissions(permissions)?;
    tmp.persist(to)?;
    Ok(Some(bytes))
}

/// The names in `dir` that match `pat`, and those of them that are not UTF-8.
fn artifact_names(
    ws: &Workspace,
    dir: &Path,
    pat: &str,
) -> std::io::Result<(std::os::fd::OwnedFd, Vec<String>, Vec<String>)> {
    let directory = artifact_directory(ws, dir)?;
    let (mut names, mut odd) = (Vec::new(), Vec::new());
    for entry in rustix::fs::Dir::read_from(&directory)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy();
        if name == "." || name == ".." || !wildcard(pat, &name) {
            continue;
        }
        match entry.file_name().to_str() {
            Ok(name) => names.push(name.to_owned()),
            Err(_) => odd.push(name.into_owned()),
        }
    }
    names.sort();
    Ok((directory, names, odd))
}

fn artifact_directory(ws: &Workspace, dir: &Path) -> std::io::Result<std::os::fd::OwnedFd> {
    use rustix::fs::{Mode, OFlags, open, openat};
    let roots = [&ws.src, &ws.build, &ws.tmp];
    let (root, rel) = if let Some(job) = &ws.job {
        // A tree slot may have sibling gate builds. Keep the no-follow walk
        // from the job root, but only collect inside this build's roots.
        if ws.slot && ws.clone.is_none() && !roots.iter().any(|root| dir.starts_with(root)) {
            return Err(std::io::Error::other("artifact directory outside build"));
        }
        dir.strip_prefix(job).ok().map(|rel| (job, rel))
    } else {
        roots
            .into_iter()
            .filter(|r| !r.is_empty())
            .find_map(|root| dir.strip_prefix(root).ok().map(|rel| (root, rel)))
    }
    .ok_or_else(|| std::io::Error::other("artifact directory outside workspace"))?;
    let flags = OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut fd = open(root.as_str(), flags, Mode::empty())?;
    for part in rel.components() {
        let std::path::Component::Normal(name) = part else {
            return Err(std::io::Error::other("invalid artifact path"));
        };
        fd = openat(&fd, name, flags, Mode::empty())?;
    }
    Ok(fd)
}

/// File operations and clone locks for [`checkout`] and [`remove_job`].
impl Local {
    /// Exclusive use of the shared clone `clone` (its config, refs and worktrees) for a
    /// checkout or a removal, until the lock is dropped.
    pub(super) fn lock_clone(&self, clone: &str) -> Result<crate::lock::FileLock, HostError> {
        // A file beside the clone: across processes (a builder and `build shell`).
        let _idle = crate::service::suspend_budget();
        crate::lock::FileLock::lock(Path::new(&format!("{clone}.lock")))
            .map_err(|e| HostError::Failed(format!("locking {clone}: {e}")))
    }
    /// [`Self::lock_clone`] without waiting: `None` while another holds it.
    fn try_lock_clone(&self, clone: &str) -> Result<Option<crate::lock::FileLock>, HostError> {
        crate::lock::FileLock::try_lock(Path::new(&format!("{clone}.lock")))
            .map_err(|e| HostError::Failed(format!("locking {clone}: {e}")))
    }

    pub(super) fn exists(&self, path: &str) -> Result<bool, HostError> {
        Ok(std::fs::symlink_metadata(path).is_ok())
    }
    /// `path` is a directory itself, not a link to one.
    pub(super) fn is_dir(&self, path: &str) -> Result<bool, HostError> {
        Ok(
            std::fs::symlink_metadata(path)
                .is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink()),
        )
    }
    pub(super) fn mkdirs(&self, path: &str) -> Result<(), HostError> {
        std::fs::create_dir_all(path).map_err(|e| HostError::Failed(format!("{path}: {e}")))
    }
    pub(super) fn remove(&self, path: &str) -> Result<(), HostError> {
        match std::fs::symlink_metadata(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(HostError::Failed(format!("reading {path}: {e}"))),
            Ok(m) if m.is_dir() => remove_dir(Path::new(path)),
            Ok(_) => std::fs::remove_file(path)
                .map_err(|e| HostError::Failed(format!("removing {path}: {e}"))),
        }
    }
}

/// Remove the directory `path` and everything below it. A test can leave directories
/// their owner cannot change (hgl-ai#1594, hgl-ai#1707): this user's directories get
/// those rights first, and no link is followed.
pub(crate) fn remove_dir(path: &Path) -> Result<(), HostError> {
    use std::os::unix::ffi::OsStrExt as _;
    let failed =
        |e: &dyn std::fmt::Display| HostError::Failed(format!("removing {}: {e}", path.display()));
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(failed(&"not a directory that can be removed"));
    };
    let dir = std::fs::File::open(parent).map_err(|e| failed(&e))?;
    let name = std::ffi::CString::new(name.as_bytes()).map_err(|e| failed(&e))?;
    removal(path, crate::cache::remove_at_detailed(&dir, &name))
}

/// The outcome of removing `path`. `ENOENT` also means an entry that went during the walk,
/// which leaves the rest: it is success only where `path` itself is gone.
fn removal(path: &Path, done: Result<(), crate::cache::RemoveError>) -> Result<(), HostError> {
    match done {
        Ok(()) => Ok(()),
        Err(e) if e.errno == rustix::io::Errno::NOENT && gone(path) => Ok(()),
        Err(e) => {
            let at = if e.parent {
                Path::new("..")
            } else if e.path.as_os_str().is_empty() {
                Path::new(".")
            } else {
                &e.path
            };
            Err(HostError::Failed(format!(
                "removing {}: {} at {} (uid {})",
                path.display(),
                std::io::Error::from(e.errno),
                at.display(),
                e.uid
            )))
        }
    }
}

fn gone(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

/// Reclaim retired slot outputs after the build, while the checkout is still held.
/// Try each retirement independently so an unopenable one cannot strand newer output.
fn clean_retired_builds(dir: &Path) -> std::io::Result<()> {
    let tmp = dir.join("tmp");
    let scratch = match crate::cache::at::open_pinned(&tmp) {
        Ok(scratch) => scratch,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in rustix::fs::Dir::read_from(&scratch)? {
        let entry = entry?;
        let name = entry.file_name();
        if name
            .to_bytes()
            .starts_with(super::RETIRED_BUILD_PREFIX.as_bytes())
            && let Err(error) = crate::cache::remove_at_detailed(&scratch, name)
        {
            tracing::warn!(?name, %error, "could not reclaim retired build output");
        }
    }
    Ok(())
}

/// Largest bundle a worktree job may name.
const MAX_BUNDLE_BYTES: u64 = 4 << 30;

/// A worktree job's host-local source (hgl-ai#1321), checked before git reads it: no
/// component of the path is a link (a link could lead where the requester did not mean to
/// read), and it is a git directory (itself, or the `.git` of a worktree root) or a
/// `.bundle` file of git's own format. Returns the path git is handed. It reads nothing from
/// the source, and the later fetch writes nothing in it.
pub(crate) fn worktree_source(source: &str) -> Result<String, String> {
    crate::build::check_worktree_source(source).map_err(|e| e.to_string())?;
    let bad = |why: &str| format!("worktree source {source}: {why}");
    let mut walked = PathBuf::new();
    for part in Path::new(source).components() {
        walked.push(part);
        if matches!(part, std::path::Component::Normal(_)) {
            let m = std::fs::symlink_metadata(&walked).map_err(|e| bad(&e.to_string()))?;
            if m.file_type().is_symlink() {
                return Err(bad("the path passes through a link"));
            }
        }
    }
    let plain = |p: &Path, dir: bool| {
        std::fs::symlink_metadata(p).is_ok_and(|m| {
            !m.file_type().is_symlink() && if dir { m.is_dir() } else { m.is_file() }
        })
    };
    let git_dir = |p: &Path| plain(&p.join("HEAD"), false) && plain(&p.join("objects"), true);
    let path = Path::new(source);
    if plain(path, true) {
        let dot_git = path.join(".git");
        let dir = if git_dir(path) {
            path.to_path_buf()
        } else if plain(&dot_git, true) && git_dir(&dot_git) {
            dot_git
        } else {
            return Err(bad("not a git directory"));
        };
        return Ok(dir.display().to_string());
    }
    if plain(path, false) && source.ends_with(".bundle") {
        use std::io::Read;
        let len = std::fs::metadata(path)
            .map_err(|e| bad(&e.to_string()))?
            .len();
        if len > MAX_BUNDLE_BYTES {
            return Err(bad("the bundle is too large"));
        }
        let mut magic = [0u8; 16];
        let read = std::fs::File::open(path)
            .and_then(|mut f| f.read_exact(&mut magic))
            .is_ok();
        if !read
            || !(magic.starts_with(b"# v2 git bundle") || magic.starts_with(b"# v3 git bundle"))
        {
            return Err(bad("not a git bundle"));
        }
        return Ok(source.to_string());
    }
    Err(bad("not a git directory or a bundle file"))
}

/// Inspect only complete lines at the end of a failed profiled step.
fn diagnostic_tail(log: &Path) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let tail = || -> std::io::Result<String> {
        let mut file = std::fs::File::open(log)?;
        let len = file.metadata()?.len();
        file.seek(SeekFrom::Start(len.saturating_sub(8192)))?;
        let mut bytes = Vec::new();
        file.take(8192).read_to_end(&mut bytes)?;
        let text = String::from_utf8_lossy(&bytes);
        Ok(if len > 8192 {
            text.split_once('\n').map_or("", |(_, rest)| rest)
        } else {
            &text
        }
        .to_owned())
    };
    tail().unwrap_or_default()
}

fn cargo_fetch_unavailable(tail: &str) -> bool {
    let cargo = [
        "failed to download",
        "download of ",
        "failed to get ",
        "failed to fetch",
        "unable to update",
        "no matching package named",
    ]
    .iter()
    .any(|s| tail.contains(s));
    cargo
        && [
            "--offline",
            "Could not resolve host",
            "Could not resolve hostname",
            "Operation not permitted",
            "Permission denied",
            "Network is unreachable",
        ]
        .iter()
        .any(|s| tail.contains(s))
}

/// The last non-blank line of `log`, redacted, escaped and bounded for fetch diagnostics.
pub(crate) fn log_tail(log: &Path) -> String {
    diagnostic_line(&diagnostic_tail(log))
}

fn diagnostic_line(tail: &str) -> String {
    let line = tail
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("see step log");
    crate::redact::single_line(line.trim(), 384)
}

fn step_diagnostic(tail: &str) -> String {
    format!("Seatbelt builder-step: {}", diagnostic_line(tail))
}

/// Run `cmd` under `spec` with stdout and stderr into `log`, unrecorded: a foreground
/// build's and `build shell`'s runner ([`Launcher::unrecorded`]).
pub fn run_capped(cmd: &Command, spec: CapSpec, log: &Path, cancel: &Cancel) -> StepRun {
    match Launcher::unrecorded().start("step", &[], &[]) {
        Ok(launch) => launch.run(cmd, spec, log, cancel),
        Err(e) => StepRun {
            error: Some(format!("starting the step: {e}")),
            ..StepRun::default()
        },
    }
}

/// [`run_capped`] for a child that must not hold the supervisor's log (hgl-ai#559 A5):
/// see [`super::launch::Launch::run_piped`].
pub fn run_capped_piped(cmd: &Command, spec: CapSpec, log: &Path, cancel: &Cancel) -> StepRun {
    match Launcher::unrecorded().start("fetch", &[], &[]) {
        Ok(launch) => launch.run_piped(cmd, spec, log, cancel),
        Err(e) => StepRun {
            error: Some(format!("starting the step: {e}")),
            ..StepRun::default()
        },
    }
}

impl From<std::process::Output> for RawOut {
    fn from(o: std::process::Output) -> Self {
        Self {
            ok: o.status.success(),
            code: o.status.code(),
            stdout: o.stdout,
            stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
        }
    }
}

impl From<std::process::Output> for Out {
    fn from(o: std::process::Output) -> Self {
        RawOut::from(o).into()
    }
}

impl Executor for Local {
    fn unit_launcher(&self) -> Option<&Launcher> {
        Some(&self.launcher)
    }

    fn settle_tree(&self) -> Result<(), HostError> {
        self.launcher
            .settle_tree()
            .map_err(|e| HostError::Failed(e.to_string()))
    }

    fn kind(&self) -> &'static str {
        "local"
    }

    fn build_roots(&self) -> Option<super::BuildRoots> {
        use sha2::{Digest, Sha256};
        use std::os::unix::ffi::OsStrExt as _;

        let generation = self.generation()?;
        Some(super::BuildRoots {
            root: hex::encode(Sha256::digest(self.root.as_os_str().as_bytes())),
            generation,
        })
    }

    fn platform(&self) -> Platform {
        self.platform
    }

    fn sdk(&self, name: &str) -> Option<String> {
        // A step must name the exact prefixes used for stamps and read grants,
        // without traversing a configured alias outside its profile.
        if matches!(name, "hgraph-sdks" | "hgraph-deps")
            && let Some(cache) = hgraph_sdk::Cache::configured(self)
        {
            let path = if name == "hgraph-sdks" {
                cache.root
            } else {
                cache.deps
            };
            return Some(path.display().to_string());
        }
        self.sdk.get(name).map(|p| {
            crate::config::expand(p)
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| p.clone())
        })
    }

    fn sdk_names(&self) -> Vec<String> {
        self.sdk.keys().cloned().collect()
    }

    fn resource_rust(
        &self,
        checkout: &Path,
        locked: Option<(&Path, &Path)>,
        log_dir: &Path,
        cancel: &Cancel,
    ) -> Result<crate::cache::fetch_env::Rust, String> {
        use super::toolchain;
        use crate::cache::fetch_env;
        let home = crate::cache::service_home().map_err(|e| e.to_string())?;
        let rust = fetch_env::Rust {
            rustup_home: self.children_rustup_home(&home),
            toolchain: None,
        };
        let Some((manifest, cargo)) = locked else {
            return Ok(rust);
        };
        let path = std::env::var_os("PATH").unwrap_or_default();
        let paths = super::fetch::Paths {
            checkout: checkout.to_owned(),
            src: manifest.parent().unwrap().to_owned(),
            layout: self.fetch_layout()?,
            rust,
        };
        let src = self.provision_rust(&paths, Some(cargo), &home, &path, log_dir, cancel)?;
        // Resolve a proxy outside the sandbox. A checkout pin overrides the
        // host default for both the neutral fetch cwd and the producer.
        if fetch_env::rustup_proxy(cargo, &path).is_some()
            && let Some(pin) = toolchain::read_pin(src)?
        {
            return Ok(fetch_env::Rust {
                toolchain: Some(pin.channel),
                ..paths.rust
            });
        }
        fetch_env::resolve_rust(
            &home,
            paths.rust.rustup_home,
            cargo,
            &path,
            &paths.layout.root,
            fetch_env::RESOLVE_LIMIT,
        )
        .map_err(|e| e.to_string())
    }
    fn resource_git(
        &self,
        dir: &Path,
        args: &[&str],
        remote: Option<&Path>,
        cancel: &Cancel,
    ) -> std::io::Result<Out> {
        self.launcher
            .start("git", &[dir], &remote.into_iter().collect::<Vec<_>>())?
            .capture_within(
                &self.git_command(dir, args),
                self.waits.get().fetch_main,
                cancel,
            )
            .map(Out::from)
    }
    fn resource_sdks(&self) -> std::io::Result<super::ResourceSdks> {
        let prefixes = self
            .sdk_names()
            .into_iter()
            .filter_map(|name| self.sdk(&name).map(|path| (name, path)))
            .collect();
        let mut readable = Vec::new();
        let commits = self.grant_sdks(|path| {
            readable.push(path.canonicalize()?);
            Ok(())
        })?;
        readable.sort();
        readable.dedup();
        Ok(super::ResourceSdks {
            prefixes,
            commits,
            readable,
        })
    }

    fn hgraph_sdks(&self) -> Option<super::HgraphInventory> {
        hgraph_sdk::Cache::configured(self)?.inspect()
    }

    fn provision_hgraph_sdk(
        &self,
        ws: &Workspace,
        recipe: &crate::Recipe,
        opts: &crate::driver::Options,
        compiler: Option<&str>,
        cancel: &Cancel,
        waiting: &mut dyn FnMut(Option<crate::build::AdmissionWait>),
    ) -> Result<Option<(String, String)>, String> {
        let sdk = hgraph_sdk::ensure(self, ws, recipe, opts, compiler, cancel, waiting);
        // The SDK is complete and no step has a source yet. A step's copy of a source that
        // the SDK used gets the path that it has in a build without this (hgl-ai#7522).
        self.release_sources(ws);
        sdk
    }

    fn has_tool(&self, tool: &str) -> Result<bool, HostError> {
        Ok(find_on_path(tool).is_some())
    }

    fn tool_blocked(&self, tool: &str, log: &Path, cancel: &Cancel) -> Option<String> {
        if tool != "podman" || self.platform != Platform::Linux {
            return None;
        }
        self.podman_blocked(&find_on_path(tool)?, PODMAN_PROBE_LIMIT, log, cancel)
    }

    fn git(&self, cwd: &str, args: &[&str]) -> Result<Out, HostError> {
        self.git_bytes(cwd, args).map(Out::from)
    }

    fn git_bytes(&self, cwd: &str, args: &[&str]) -> Result<RawOut, HostError> {
        let cmd = self.git_command(Path::new(cwd), args);
        let fail =
            |e: std::io::Error| HostError::Failed(format!("{}: {e}", self.git.program.display()));
        self.capture_git(&cmd, None).map(RawOut::from).map_err(fail)
    }

    fn git_input(
        &self,
        cwd: &str,
        args: &[&str],
        lines: super::Lines<'_>,
    ) -> Result<Out, HostError> {
        self.capture_git(&self.git_command(Path::new(cwd), args), Some(lines))
            .map(Out::from)
            .map_err(|e| HostError::Failed(e.to_string()))
    }

    fn git_until(&self, cwd: &str, args: &[&str], cancel: &Cancel) -> Result<Out, HostError> {
        let dir = Path::new(cwd);
        let limit = self.waits.get().fetch_main;
        self.launcher
            .start("fetch", &[dir], &[])
            .and_then(|l| l.capture_within(&self.git_command(dir, args), limit, cancel))
            .map(Out::from)
            .map_err(|e| HostError::Failed(e.to_string()))
    }

    fn index_tree(&self, src: &str, repo: &str) -> Result<Out, HostError> {
        self.proof_tree(Path::new(src), repo, super::INDEX_TREE, None)
            .map(Out::from)
            .map_err(|e| HostError::Failed(e.to_string()))
    }

    fn merge_tree(&self, src: &str, repo: &str, start: &str, head: &str) -> Result<Out, HostError> {
        let args = super::merge_args(start, head);
        self.proof_tree(Path::new(src), repo, &args, None)
            .map(Out::from)
            .map_err(|e| HostError::Failed(e.to_string()))
    }

    fn merge_trees(
        &self,
        src: &str,
        repo: &str,
        merges: &[(&str, &str)],
    ) -> Result<Out, HostError> {
        let lines = super::merge_lines(merges);
        let lines = Some(super::Lines::Each(&lines));
        self.proof_tree(Path::new(src), repo, super::MERGES, lines)
            .map(Out::from)
            .map_err(|e| HostError::Failed(e.to_string()))
    }

    fn conflict_paths(
        &self,
        src: &str,
        repo: &str,
        base: &str,
        head: &str,
    ) -> Result<Out, HostError> {
        self.proof_tree(
            Path::new(src),
            repo,
            &super::conflict_args(base, head),
            None,
        )
        .map(Out::from)
        .map_err(|e| HostError::Failed(e.to_string()))
    }

    fn fetch_main(&self, src: &str, repo: &str, cancel: &Cancel) -> Result<(), HostError> {
        self.fetch_tree_main(Path::new(src), repo, cancel)
            .map_err(|e| HostError::Failed(e.to_string()))
    }

    fn prepare(&self, c: &Checkout) -> Result<Workspace, Prep> {
        checkout(self, &self.root.display().to_string(), c)
    }

    fn stage_git(
        &self,
        ws: &Workspace,
        dep: &crate::recipe::GitDependency,
        url: &str,
    ) -> Result<String, HostError> {
        super::stage_git(self, |path| self.mkdirs(path), ws, dep, url)
    }

    fn fetch_git_cargo(
        &self,
        ws: &Workspace,
        mirror: &str,
        cargo: Option<&CargoPaths>,
        log_dir: &Path,
        cancel: &Cancel,
    ) -> Result<(), String> {
        if self.platform != Platform::Macos
            || self.mac_mode(ws).map_err(|e| e.to_string())? != MacStepMode::MultiUser
        {
            return Ok(());
        }
        let scratch =
            tempfile::tempdir_in(&ws.tmp).map_err(|e| format!("Cargo fetch scratch: {e}"))?;
        let src = scratch.path().join("src");
        // Materialize only the local pin, with no host Git configuration, hooks, or
        // network. The existing profiled fetch runs Cargo from its own clean directory.
        let mut cmd = Command::new(&self.git.program);
        cmd.current_dir(scratch.path())
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args([
                "-c",
                "protocol.allow=never",
                "-c",
                "protocol.file.allow=always",
            ])
            .args([
                "clone",
                "--quiet",
                "--no-local",
                "--template=",
                "--",
                mirror,
            ])
            .arg(&src);
        let cloned = self
            .launcher
            .start("git", &[scratch.path()], &[Path::new(mirror)])
            .and_then(|launch| launch.capture(&cmd));
        if !cloned.is_ok_and(|out| out.status.success()) {
            return Err("could not materialize the pinned checkout for Cargo fetch".into());
        }
        let mut dependency = ws.clone();
        dependency.src = src.to_string_lossy().into_owned();
        std::fs::create_dir_all(log_dir).map_err(|e| format!("Cargo fetch logs: {e}"))?;
        self.profiled_fetch(
            &dependency,
            ".",
            cargo,
            FetchInputs::default(),
            log_dir,
            cancel,
        )
        .map(|_| ())
    }

    fn gate_preflight(
        &self,
        ws: &Workspace,
        dir: &str,
        log: &Path,
        cancel: &Cancel,
    ) -> Option<String> {
        let lock = Path::new(&ws.src).join(dir).join("Cargo.lock");
        if self.platform != Platform::Macos || !lock.is_file() {
            return None;
        }
        match crate::cache::needs_profile(self.require_seatbelt) {
            Ok(false) => return None,
            Err(_) => return Some("could not determine the builder profile".into()),
            Ok(true) => {}
        }
        // Fetch for this host using the same Cargo home and profile as the recipe.
        let script = r#"host=$(rustc -vV | sed -n 's/^host: //p')
cargo fetch --offline --locked --target "$host""#;
        let step = StepSpec {
            cxx_seed: None,
            limit_slice: false,
            track_profile: false,
            slice: Default::default(),
            scratch: None,
            name: "cargo-preflight".into(),
            cwd: dir.into(),
            cargo: None,
            script: script.into(),
            env: Vec::new(),
            mem_bytes: 1 << 30,
            time: Duration::from_secs(120),
            address_limit: false,
            pooled: false,
            macos_debug: false,
        };
        let cap = CapSpec::new(step.mem_bytes)
            .with_time(step.time)
            .with_address_limit(false);
        match self.profiled_step(ws, &step, log, cancel, cap) {
            Ok(r) if r.error.as_deref() == Some(crate::store::CARGO_CACHE_MISS) => r.error,
            // An invalid manifest or lockfile is for the recipe to diagnose.
            Ok(_) => None,
            Err(_) => Some("could not start the offline Cargo preflight".into()),
        }
    }

    fn fetch_dependencies(
        &self,
        ws: &Workspace,
        dir: &str,
        cargo: Option<&CargoPaths>,
        inputs: FetchInputs<'_>,
        log_dir: &Path,
        cancel: &Cancel,
    ) -> Result<Vec<(String, String)>, String> {
        if self.platform == Platform::Macos {
            // Before the first step, which without it ends in the linker's own words.
            self.apple()
                .map_err(|why| format!("{why}. Repair: {}", crate::cache::apple::REPAIR))?;
            match self.mac_mode(ws) {
                Ok(MacStepMode::MultiUser) => {
                    return self.profiled_fetch(ws, dir, cargo, inputs, log_dir, cancel);
                }
                Ok(_) => {}
                Err(e) => return Err(format!("Seatbelt builder-step: {e}")),
            }
        }
        self.plain_sources(ws, inputs.sources, log_dir, cancel)
    }

    fn cxx_store(
        &self,
        ws: &Workspace,
        repo: &str,
        url: &str,
        cancel: &Cancel,
    ) -> Option<super::CxxStore> {
        self.open_store(ws, repo, url, cancel)
    }

    fn rust_seed(
        &self,
        ws: &Workspace,
        repo: &str,
        url: Option<&str>,
        gib: u32,
        cancel: &Cancel,
    ) -> Result<Option<super::RustSeed>, HostError> {
        self.begin_rust_seed(ws, repo, url, gib, cancel)
            .map_err(|e| HostError::Failed(format!("Rust seed: {e}")))
    }

    fn incremental_bytes(&self, ws: &Workspace) -> Option<u64> {
        ccache::incremental_bytes(Path::new(&ws.build))
            .inspect_err(|error| tracing::warn!(%error, "incremental state not measured"))
            .ok()
    }

    fn stage_ccache(
        &self,
        ws: &Workspace,
        source: &crate::recipe::Source,
        log_dir: &Path,
        cancel: &Cancel,
    ) -> Option<super::CxxTools> {
        match self.ccache_tools(ws, source, log_dir, cancel) {
            Ok(tools) => Some(tools),
            Err(error) => {
                tracing::warn!(%error, "ccache unavailable, compiling normally");
                None
            }
        }
    }

    fn prepare_step_dirs(&self, ws: &Workspace, indices: &[usize]) -> Result<String, HostError> {
        let create = || -> std::io::Result<String> {
            let root = Path::new(&ws.tmp).canonicalize()?;
            for index in indices {
                let dir = root.join(format!("s{index}"));
                match std::fs::create_dir(&dir) {
                    Ok(()) => {}
                    Err(e)
                        if e.kind() == std::io::ErrorKind::AlreadyExists
                            && dir.symlink_metadata()?.is_dir() => {}
                    Err(e) => return Err(e),
                }
            }
            Ok(root.display().to_string())
        };
        create().map_err(|e| HostError::Failed(e.to_string()))
    }

    fn run_step(&self, ws: &Workspace, step: &StepSpec, log: &Path, cancel: &Cancel) -> StepRun {
        let spec = CapSpec::new(step.mem_bytes)
            .with_time(step.time)
            .with_address_limit(step.address_limit)
            .with_pooled(step.pooled);
        // A lane that owns its rustup home names it to every step (BUILD-19).
        let rustup = self.toolchain_dir();
        let direct = |launch: &mut super::launch::Launch| {
            if ws.job.is_some() {
                #[cfg(target_os = "linux")]
                let mapped = {
                    let mounts = super::mounts::Mounts::for_job(ws, self)?;
                    let mut mapped = step.clone();
                    mounts.map_environment(&mut mapped.env);
                    // task_environment appends the supervisor's Cargo home
                    // after all recipe variables. Keep the host grant above.
                    if let Some(CargoPaths::Task { home }) = &mut mapped.cargo {
                        *home = mounts.translate(&home.to_string_lossy()).into();
                    }
                    launch.mounts = Some(mounts);
                    mapped
                };
                #[cfg(target_os = "linux")]
                let step = &mapped;
                return inherited_step(
                    step,
                    &Path::new(&ws.src).join(&step.cwd),
                    Path::new(step.scratch.as_deref().unwrap_or(&ws.tmp)),
                    launch.nonce(),
                    rustup.as_deref(),
                    None,
                );
            }
            let mut cmd = direct_step(ws, step);
            if let Some(dir) = &rustup {
                cmd.env("RUSTUP_HOME", dir);
            }
            Ok(cmd)
        };
        if self.platform != Platform::Macos {
            return self
                .run_step_cmd(ws, step, direct, spec, log, cancel)
                .unwrap_or_else(|e| StepRun {
                    error: Some(format!("starting the step: {e}")),
                    ..Default::default()
                });
        }

        self.mac_mode(ws)
            .and_then(|mode| {
                if step.track_profile && mode != MacStepMode::MultiUser {
                    return Err(std::io::Error::other(
                        "concurrent steps require fresh profiles",
                    ));
                }
                tracing::info!(mode = mode.label(), "macOS local build step");
                match mode {
                    MacStepMode::MultiUser => self.profiled_step(ws, step, log, cancel, spec),
                    MacStepMode::Inherited => {
                        let apple = self.apple().map_err(std::io::Error::other)?;
                        let inherited = |launch: &mut super::launch::Launch| {
                            inherited_step(
                                step,
                                &Path::new(&ws.src).join(&step.cwd),
                                Path::new(step.scratch.as_deref().unwrap_or(&ws.tmp)),
                                launch.nonce(),
                                rustup.as_deref(),
                                apple.as_ref(),
                            )
                        };
                        self.run_step_cmd(ws, step, inherited, spec, log, cancel)
                    }
                    MacStepMode::ConsoleUser => {
                        self.run_step_cmd(ws, step, direct, spec, log, cancel)
                    }
                }
            })
            .unwrap_or_else(|e| StepRun {
                error: Some(format!("Seatbelt builder-step: {e}")),
                ..Default::default()
            })
    }

    fn collect(
        &self,
        ws: &Workspace,
        cwd: &str,
        patterns: &[String],
        env: &[(String, String)],
        target: super::ArtifactTarget<'_>,
        cancel: &Cancel,
    ) -> super::Collected {
        use std::os::unix::fs::MetadataExt;
        let base = Path::new(&ws.src).join(cwd);
        let mut out = super::Collected::default();
        'patterns: for p in patterns {
            let p = expand_vars(p, env);
            let full = if Path::new(&p).is_absolute() {
                PathBuf::from(&p)
            } else {
                base.join(&p)
            };
            let (dir, pat) = match (full.parent(), full.file_name()) {
                (Some(d), Some(f)) => (d.to_path_buf(), f.to_string_lossy().into_owned()),
                _ => continue,
            };
            let dest = &target.place(&dir.to_string_lossy());
            let (directory, names, odd) = loop {
                match artifact_names(ws, &dir, &pat) {
                    Ok(found) => break found,
                    Err(e) if !host_fault(&e) => continue 'patterns,
                    Err(_) if target.again.again(cancel) => {}
                    Err(_) if cancel.is_cancelled() => return out,
                    Err(e) => {
                        out.lose(&p, format!("could not be listed: {e}"));
                        continue 'patterns;
                    }
                }
            };
            for name in odd {
                out.leave(&name, "has a name that is not UTF-8");
            }
            for n in names {
                if n.contains(['\n', '\r']) || dest.to_string_lossy().contains(['\n', '\r']) {
                    out.leave(&n, "has a line break in its name");
                    continue;
                }
                use rustix::fs::{Mode, OFlags, openat};
                let open = || {
                    openat(
                        &directory,
                        n.as_str(),
                        OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                        Mode::empty(),
                    )
                    .map(std::fs::File::from)
                    .map_err(std::io::Error::from)
                    .and_then(|file| file.metadata().map(|meta| (file, meta)))
                };
                let mut opened = open();
                while opened.as_ref().is_err_and(host_fault) && target.again.again(cancel) {
                    opened = open();
                }
                if cancel.is_cancelled() {
                    return out;
                }
                let (mut file, meta) = match opened {
                    Ok(opened) => opened,
                    Err(e) if host_fault(&e) => {
                        out.lose(&n, format!("could not be opened: {e}"));
                        continue;
                    }
                    Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
                        out.leave(&n, super::NOT_REGULAR);
                        continue;
                    }
                    Err(e) => {
                        out.leave(&n, format!("could not be opened: {e}"));
                        continue;
                    }
                };
                // A command can set the mtime back, but not the ctime.
                let version = format!(
                    "{}:{}:{}:{}:{}:{}:{}",
                    meta.dev(),
                    meta.ino(),
                    meta.len(),
                    meta.mtime(),
                    meta.mtime_nsec(),
                    meta.ctime(),
                    meta.ctime_nsec()
                );
                if !target.seen.insert((dir.join(&n), version)) {
                    continue;
                }
                let (from, to) = (dir.join(&n), dest.join(&n));
                if let Some(why) = target.taken(&from, &to) {
                    out.leave(&n, why);
                    continue;
                }
                if target.keeps(&to) {
                    continue;
                }
                if !meta.is_file() {
                    out.leave(&n, super::NOT_REGULAR);
                    continue;
                }
                let budget = match target.room(meta.len()) {
                    Ok(budget) => budget,
                    Err(why) => {
                        out.leave(&n, why);
                        continue;
                    }
                };
                loop {
                    let copied = std::io::Seek::rewind(&mut file)
                        .and_then(|()| copy_artifact(&file, &meta, dest, &to, budget));
                    match copied {
                        Ok(Some(bytes)) => {
                            target.again.copied();
                            target.spent.add(bytes, &from, &to);
                            out.files.push(to);
                        }
                        Ok(None) => out.leave(&n, "grew over the limit while it was copied"),
                        Err(_) if target.again.again(cancel) => continue,
                        Err(_) if cancel.is_cancelled() => return out,
                        Err(e) => out.lose(&n, e),
                    }
                    break;
                }
            }
        }
        out
    }

    fn settle(&self, dir: Option<&str>) -> Result<(), HostError> {
        match dir {
            Some(dir) => self.launcher.settle(Some(dir)),
            None => self.launcher.settle_outside(&[]),
        }
        .map_err(|e| HostError::Failed(e.to_string()))
    }

    fn settle_for(&self, dir: Option<&str>, key: Option<&str>) -> Result<(), HostError> {
        match dir {
            Some(dir) => self.launcher.settle(Some(dir)),
            None => self.launcher.settle_outside_for(&[], key),
        }
        .map_err(|e| HostError::Failed(e.to_string()))
    }

    fn sweep_commands(&self) -> Result<(), HostError> {
        self.launcher
            .settle(None)
            .map_err(|e| HostError::Failed(e.to_string()))
    }

    fn settle_outside(&self, others: &[String]) -> Result<(), HostError> {
        self.launcher
            .settle_outside(others)
            .map_err(|e| HostError::Failed(e.to_string()))
    }

    fn settle_outside_for(&self, others: &[String], key: Option<&str>) -> Result<(), HostError> {
        self.launcher
            .settle_outside_for(others, key)
            .map_err(|e| HostError::Failed(e.to_string()))
    }

    fn unsettled(&self) -> bool {
        self.launcher.unsettled()
    }

    fn kept_changes(&self) -> Option<tokio::sync::watch::Receiver<()>> {
        self.launcher.kept_changes()
    }

    fn keeps(&self, nonce: &str) -> Result<bool, HostError> {
        self.launcher
            .keeps(nonce)
            .map_err(|e| HostError::Failed(e.to_string()))
    }

    fn has_kept(&self, nonce: &str) -> bool {
        self.launcher.has_kept(nonce)
    }

    fn set_aside(&self, nonce: &str) -> Result<(), HostError> {
        self.launcher
            .set_aside(nonce)
            .map_err(|e| HostError::Failed(e.to_string()))
    }

    fn keep_apart(&self, ws: &Workspace) -> Result<(), HostError> {
        self.mkdirs(&format!("{}/downloads", ws.build))?;
        let mut apart = self.apart.lock().unwrap_or_else(|e| e.into_inner());
        apart.insert(ws.build.clone());
        Ok(())
    }

    fn cleanup(&self, ws: &Workspace) -> Result<(), HostError> {
        self.release_sources(ws);
        self.apart
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&ws.build);
        if ws.slot
            && ws.clone.is_none()
            && self.generation().is_some()
            && let Some(dir) = ws.job.as_deref().map(Path::new)
            && let Err(error) = clean_retired_builds(dir)
        {
            tracing::warn!(%error, "could not scan for retired build output");
        }
        remove_job(self, ws)
    }

    fn clean_all(&self, keep: &std::collections::BTreeSet<String>) -> Result<(), HostError> {
        self.clean_generations(true, keep)
    }

    fn clean_older(&self, keep: &std::collections::BTreeSet<String>) -> Result<(), HostError> {
        let pending = std::mem::take(
            &mut *self
                .deferred_trims
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        );
        let stop = super::build_stop();
        for path in pending {
            self.reclaim_sources(&path, &stop.stop);
        }
        self.clean_generations(false, keep)
    }

    fn take_over(&self, cancel: &Cancel) -> Result<Takeover, HostError> {
        let Some(generation) = &self.generation else {
            return Ok(Takeover::default());
        };
        let failed =
            |e: std::io::Error| HostError::Failed(format!("taking the executor over: {e}"));
        let survey = self.launcher.take_over().map_err(failed)?;
        let proves = self.launcher.proves_empty() == Some(true);
        let n = generation.load(Ordering::SeqCst);
        // A session proves nothing, for a command cut off and for one that ended by
        // itself alike: every root is replaced at each start. A cgroup's roots are kept
        // unless a container that holds one does not empty.
        let replaced = !proves || survey.unproven.iter().any(|roots| self.may_write(roots));
        if replaced {
            write_generation(&self.root, n + 1).map_err(failed)?;
            generation.store(n + 1, Ordering::SeqCst);
            self.hold_generation(n + 1).map_err(failed)?;
        }
        // Every writable root of this generation is a directory of the lane's own before
        // anything is made in it (hgl-ai#778 r3 7180 F4).
        self.own_roots()?;
        // What a crash cut off while it was published, and empty slices. An outgoing builder
        // may still publish and use its own slice: then a later start removes them.
        if survey.live == 0 && !crate::live::shared(&self.root).map_err(failed)? {
            self.launcher.drop_slices();
            if let Err(e) = super::source::drop_partials(&self.sources_dir().join("archives")) {
                tracing::warn!("removing partial source archives: {e}");
            }
        }
        if let Some(cache) = hgraph_sdk::Cache::configured(self)
            && let Err(e) = cache.startup()
        {
            tracing::warn!("preparing SDK inventory: {e}");
        }
        // A new toolchain root gets its default before the lane takes a job.
        if let Some(default) = self.provision(cancel)? {
            tracing::info!(toolchain = %default, root = ?self.toolchain_dir(), "the lane's rustup home");
        }
        Ok(Takeover {
            replaced,
            generation: Some(if replaced { n + 1 } else { n }),
            records: survey.dead,
            killed: survey.killed,
            live: survey.live,
        })
    }

    fn end_left(&self, owner: u32) -> Result<bool, HostError> {
        let left = self.launcher.end_left(owner).map_err(|e| {
            HostError::Failed(format!("ending what another builder left here: {e}"))
        })?;
        // Where containers prove nothing each start has roots of its own.
        Ok(self.launcher.proves_empty() == Some(true)
            && left.iter().any(|roots| self.may_write(roots)))
    }

    fn cargo_cache_slots(&self) -> Result<Vec<String>, HostError> {
        let dir = self.cargo_cache_dir();
        let error = |e| HostError::Failed(format!("listing Cargo cache {}: {e}", dir.display()));
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(error(e)),
        };
        let mut slots = Vec::new();
        for entry in entries {
            let entry = entry.map_err(error)?;
            if entry.file_type().map_err(error)?.is_dir()
                && let Ok(name) = entry.file_name().into_string()
            {
                slots.push(name);
            }
        }
        Ok(slots)
    }

    fn cargo_cache_path(&self, slot: &str) -> String {
        self.cargo_cache_dir().join(slot).display().to_string()
    }

    fn cargo_cache_size(&self, path: &str) -> Result<u64, HostError> {
        Ok(crate::git::dir_size(Path::new(path)))
    }

    fn remove_cargo_cache(&self, path: &str) -> Result<(), HostError> {
        self.remove(path)
    }

    fn probe(&self, tools: &[String]) -> Result<Probe, HostError> {
        let mut p = Probe {
            hgraph_sdks: self.hgraph_sdks(),
            free_gb: free_gb(&self.root),
            ..Probe::default()
        };
        // The tools of the lane's own rustup home, never installing (BUILD-19).
        let rustup = self.toolchain_dir();
        for t in tools {
            if let Some(v) = version(t, rustup.as_deref()) {
                p.toolchains.insert(t.clone(), v);
            }
        }
        Ok(p)
    }

    fn shell(&self, ws: &Workspace, env: &[(String, String)]) -> std::io::Result<i32> {
        let sh = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
        let mut c = Command::new(sh);
        c.arg("-i").current_dir(&ws.src);
        for (k, v) in env {
            c.env(k, v);
        }
        Ok(c.status()?.code().unwrap_or(1))
    }
}

/// Remove `root/name` and everything below it, through directory handles.
fn remove_root(root: &Path, name: &str) -> Result<(), HostError> {
    use rustix::fs::{CWD, Mode, OFlags, openat};
    let failed = |e: &dyn std::fmt::Display| {
        HostError::Failed(format!("removing {}: {e}", root.join(name).display()))
    };
    let dir = openat(
        CWD,
        root,
        OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| failed(&e))?;
    let entry = std::ffi::CString::new(name).map_err(|e| failed(&e))?;
    match crate::cache::remove_at(&dir, &entry) {
        Ok(()) => Ok(()),
        Err(rustix::io::Errno::NOENT) if gone(&root.join(name)) => Ok(()),
        Err(e) => Err(failed(&e)),
    }
}

/// The roots `seatbelt-probe fetch` (and so `doctor`) checks for the builder whose lane
/// directory is `builder`: its current generation's fetch cache, step cache and rustup
/// home (its own where provisioned, else the account's); `None` before a lane has one.
pub fn lane_probe_roots(builder: &Path) -> Option<crate::cache::StepRoots> {
    let text = std::fs::read_to_string(builder.join(GENERATION)).ok()?;
    let n: u64 = text.trim().parse().ok()?;
    let home = crate::cache::service_home().ok()?;
    let toolchain = builder.join(format!("toolchain.{n}"));
    Some(crate::cache::StepRoots {
        cache: builder.join(format!("stepcache.{n}")),
        fetch: builder.join(format!("fetch.{n}")),
        rustup_home: match toolchain.canonicalize() {
            Ok(dir) if dir.is_dir() => Some(dir),
            _ => crate::cache::fetch_env::rustup_home(&home),
        },
    })
}

/// A recorded lane's generation of roots under `root`: 1 when none was written.
fn read_generation(root: &Path) -> std::io::Result<u64> {
    match std::fs::read_to_string(root.join(GENERATION)) {
        Ok(text) => text.trim().parse().ok().filter(|n| *n > 0).ok_or_else(|| {
            std::io::Error::other(format!(
                "{} is not a generation",
                root.join(GENERATION).display()
            ))
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(1),
        Err(e) => Err(e),
    }
}

/// The lock a process holds shared while it uses generation `n` of `root`.
fn generation_lock(root: &Path, n: u64) -> PathBuf {
    root.join(format!("{GENERATION}.{n}.lock"))
}

/// Write generation `n` under `root`, whole.
fn write_generation(root: &Path, n: u64) -> std::io::Result<()> {
    std::fs::create_dir_all(root)?;
    let part = root.join(format!("{GENERATION}.part"));
    std::fs::write(&part, format!("{n}\n"))?;
    std::fs::rename(part, root.join(GENERATION))
}

pub fn find_on_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

/// The first line of `tool --version`.
fn version(tool: &str, rustup_home: Option<&Path>) -> Option<String> {
    find_on_path(tool)?;
    let mut cmd = Command::new(tool);
    cmd.arg("--version").stdin(Stdio::null());
    if let Some(dir) = rustup_home {
        cmd.env("RUSTUP_HOME", dir).env("RUSTUP_AUTO_INSTALL", "0");
    }
    let o = cmd.output().ok()?;
    let text = if o.stdout.is_empty() {
        o.stderr
    } else {
        o.stdout
    };
    String::from_utf8_lossy(&text)
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(|l| l.chars().take(120).collect())
}

/// Free space of the file system holding `p` (or its nearest existing parent), in GB
/// (10^9 bytes, as `doctor` and the bridge count it).
pub fn free_gb(p: &Path) -> Option<u64> {
    let mut p = p.to_path_buf();
    while !p.exists() {
        p = p.parent()?.to_path_buf();
    }
    let c = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()).ok()?;
    // SAFETY: `c` is a valid C string and `s` a valid statvfs to write into.
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
        return None;
    }
    #[allow(clippy::unnecessary_cast)]
    let bytes = (s.f_bavail as u64).saturating_mul(s.f_frsize as u64);
    Some(bytes / 1_000_000_000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_gate_artifacts_stay_with_their_build() {
        let task = tempfile::tempdir().unwrap();
        let root = task.path().display();
        let ws = Workspace {
            src: format!("{root}/src"),
            build: format!("{root}/tmp/reader/build"),
            tmp: format!("{root}/tmp/reader"),
            job: Some(root.to_string()),
            clone: None,
            base_sha: None,
            slot: true,
        };
        let warm = task.path().join("build");
        std::fs::create_dir(&warm).unwrap();
        std::fs::create_dir_all(&ws.build).unwrap();
        assert!(artifact_directory(&ws, Path::new(&ws.build)).is_ok());
        assert!(artifact_directory(&ws, &warm).is_err());
        assert!(artifact_directory(&ws, &Path::new(&ws.tmp).join("../../build")).is_err());
    }

    /// A directory itself, not a link to one (hgl-ai#1160), as the remote dialects read
    /// it: on Windows a junction's `symlink_metadata` reports a directory too, and only
    /// `is_symlink` tells it apart.
    #[test]
    fn is_dir_is_the_directory_itself_not_a_link_to_one() {
        let fixture = tempfile::tempdir().unwrap();
        let dir = fixture.path().join("dir");
        std::fs::create_dir(&dir).unwrap();
        let link = fixture.path().join("link");
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        let local = Local::new(fixture.path().into(), BTreeMap::new(), Git::default());
        let is_dir = |p: &Path| local.is_dir(p.to_str().unwrap()).unwrap();
        assert!(is_dir(&dir));
        assert!(!is_dir(&link));
        assert!(!is_dir(&fixture.path().join("absent")));
    }

    /// hgl-ai#1842: a podman that cannot start is reported with its error and the builder
    /// route; one that answers blocks nothing. A hung one ends at the probe's limit, and a
    /// stopped build does not wait for it.
    #[test]
    fn clean_all_removes_read_only_trees_and_reports_what_it_cannot() {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |p: &Path, m: u32| {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap()
        };
        let read_only_tree = |job: &Path| {
            let layer = job.join("tmp/s01/storage/overlay/layer");
            std::fs::create_dir_all(&layer).unwrap();
            std::fs::write(layer.join("file"), "").unwrap();
            mode(&layer, 0o555);
            mode(layer.parent().unwrap(), 0o500);
        };
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("builder");
        write_generation(&root, 2).unwrap();
        let local = Local::new(root.clone(), BTreeMap::new(), Git::default())
            .recorded_with(Method::Rlimit)
            .unwrap();
        let (older, current) = (root.join("jobs.1"), local.jobs_dir());
        for job in [older.join("old"), current.join("a"), current.join("b")] {
            read_only_tree(&job);
        }
        struct RestoreMode(PathBuf);
        impl Drop for RestoreMode {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
            }
        }
        // Outside a job directory nothing is changed: these two cannot be unlinked.
        mode(&current, 0o555);
        let restore = RestoreMode(current.clone());
        let err = local.clean_all(&Default::default()).unwrap_err();
        drop(restore);
        let HostError::Failed(why) = err else {
            panic!("{err:?}")
        };
        assert_eq!(why.lines().count(), 2, "{why}");
        for job in ["a", "b"] {
            let path = current.join(job);
            assert!(
                why.contains(&format!("removing {}: ", path.display())),
                "{why}"
            );
        }
        assert!(
            !older.exists(),
            "the older generation is removed all the same"
        );
        local.clean_all(&Default::default()).unwrap();
        assert_eq!(std::fs::read_dir(&current).unwrap().count(), 0);
    }

    /// hgl-ai#1991: a read-only `two-uid-test/storage/overlay/layer` (`chmod 555`) left
    /// inside a job's temp dir does not pin either `Local::cleanup` or `Local::clean_all`,
    /// and a symlink to a read-only directory outside is never followed.
    #[test]
    fn cleanup_and_clean_all_remove_read_only_two_uid_layer() {
        use std::os::unix::fs::PermissionsExt as _;
        struct RestoreMode(PathBuf);
        impl Drop for RestoreMode {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
            }
        }
        let mode = |p: &Path, m: u32| {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap()
        };
        let fixture = tempfile::tempdir().unwrap();
        let outside = fixture.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("kept"), "yes").unwrap();
        mode(&outside, 0o555);
        let _restore_outside = RestoreMode(outside.clone());

        let plant = |job: &Path| {
            let layer = job.join("tmp/.tmp-two-uid/two-uid-test/storage/overlay/layer");
            std::fs::create_dir_all(&layer).unwrap();
            std::fs::write(layer.join("file"), "").unwrap();
            std::os::unix::fs::symlink(&outside, layer.join("link")).unwrap();
            mode(&layer, 0o555);
        };

        let root = fixture.path().join("builder");
        write_generation(&root, 10).unwrap();
        let local = Local::new(root.clone(), BTreeMap::new(), Git::default())
            .recorded_with(Method::Rlimit)
            .unwrap();

        let leftover_gen = root.join("jobs.9");
        let leftover_job = leftover_gen.join("20261213-030704-cb394b");
        plant(&leftover_job);
        local.clean_all(&Default::default()).unwrap();
        assert!(!leftover_job.exists());
        assert!(!leftover_gen.exists());

        let active_job = local.jobs_dir().join("20261213-030705-aaaaaa");
        let ws = Workspace {
            build: active_job.join("build").display().to_string(),
            src: active_job.join("src").display().to_string(),
            tmp: active_job.join("tmp").display().to_string(),
            job: Some(active_job.display().to_string()),
            clone: None,
            base_sha: None,
            slot: false,
        };
        plant(&active_job);
        local.cleanup(&ws).unwrap();
        assert!(!active_job.exists());
        assert_eq!(
            std::fs::metadata(&outside).unwrap().permissions().mode() & 0o777,
            0o555
        );
        assert_eq!(
            std::fs::read_to_string(outside.join("kept")).unwrap(),
            "yes"
        );
    }

    /// r25 on #1851: an entry gone during the walk leaves the rest of the directory.
    #[test]
    fn a_vanished_entry_is_not_a_removed_directory() {
        let fixture = tempfile::tempdir().unwrap();
        let vanished = |path: &Path| {
            let error = crate::cache::RemoveError {
                errno: rustix::io::Errno::NOENT,
                path: "inner".into(),
                uid: 0,
                parent: false,
            };
            removal(path, Err(error))
        };
        assert!(matches!(
            vanished(fixture.path()),
            Err(HostError::Failed(_))
        ));
        vanished(&fixture.path().join("absent")).unwrap();
    }

    fn record(nonce: &str, roots: &[&Path]) -> crate::exec::record::Record {
        crate::exec::record::Record {
            nonce: nonce.into(),
            what: "step".into(),
            owner: 1,
            container: crate::exec::record::Container::Session {
                sid: None,
                leader: None,
            },
            roots: roots.iter().map(|r| r.display().to_string()).collect(),
            boot: None,
            slice: None,
        }
    }

    /// BUILD-19: a session proves nothing, so every start replaces every root: the job
    /// directories, clones, caches, and toolchain root of the next generation, which a
    /// new process reads back without reading the host account's Rust default (hgl-ai#1373).
    #[test]
    fn a_session_executor_replaces_its_roots_at_each_start() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("builder");
        let no_tools = root.join("no-tools");
        let local = Local::new(root.clone(), BTreeMap::new(), Git::default())
            .toolchain_host(no_tools.clone().into_os_string(), None)
            .recorded_with(Method::Rlimit)
            .unwrap();
        assert_eq!(local.generation(), Some(1));
        assert_eq!(local.jobs_dir(), root.join("jobs.1"));
        assert_eq!(local.clones_dir(), root.join("clone.1"));
        assert_eq!(local.fetch_dir(), Some(root.join("fetch.1")));
        assert_eq!(local.toolchain_dir(), Some(root.join("toolchain.1")));
        let t = local.take_over(&Cancel::default()).unwrap();
        assert!(t.replaced && t.records == 0, "{t:?}");
        assert_eq!(t.generation, Some(2));
        assert_eq!(local.jobs_dir(), root.join("jobs.2"));
        assert_eq!(local.clones_dir(), root.join("clone.2"));
        assert_eq!(local.fetch_dir(), Some(root.join("fetch.2")));
        assert_eq!(local.toolchain_dir(), Some(root.join("toolchain.2")));
        for dir in [
            "jobs.2",
            "clone.2",
            "fetch.2",
            "stepcache.2",
            "sources.2",
            "toolchain.2",
        ] {
            assert!(root.join(dir).is_dir(), "missing {dir}");
        }
        let next = Local::new(root.clone(), BTreeMap::new(), Git::default())
            .toolchain_host(no_tools.into_os_string(), None)
            .recorded_with(Method::Rlimit)
            .unwrap();
        assert_eq!(next.generation(), Some(2));
        assert_eq!(
            next.take_over(&Cancel::default()).unwrap().generation,
            Some(3)
        );
        assert_eq!(next.jobs_dir(), root.join("jobs.3"));
        assert_eq!(next.toolchain_dir(), Some(root.join("toolchain.3")));
        assert!(root.join("toolchain.3").is_dir());
        // Unrecorded: the layout a foreground build and `build shell` use.
        let plain = Local::new(root.clone(), BTreeMap::new(), Git::default());
        assert_eq!(plain.generation(), None);
        assert_eq!(plain.jobs_dir(), root.join("jobs"));
        assert_eq!(plain.clones_dir(), root.join("clones"));
        assert_eq!(plain.fetch_dir(), None);
        assert_eq!(plain.toolchain_dir(), None);
        assert_eq!(
            plain.take_over(&Cancel::default()).unwrap(),
            Takeover::default()
        );
    }

    /// hgl-ai#1373: an injected `toolchain_host` isolates session takeover from the
    /// builder account's `RUSTUP_TOOLCHAIN` and rustup home, so a host with no default
    /// refuses when Rust provisioning is active and serves when `rust = false`.
    #[test]
    fn a_session_takeover_without_host_rust_default_is_isolated_from_host_env() {
        let fixture = tempfile::tempdir().unwrap();
        let bin = fixture.path().join("tools");
        let empty_host = fixture.path().join("empty-rustup");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&empty_host).unwrap();
        std::fs::write(bin.join("rustup"), b"").unwrap();
        std::os::unix::fs::symlink("rustup", bin.join("cargo")).unwrap();

        let refusing = Local::new(
            fixture.path().join("refusing"),
            BTreeMap::new(),
            Git::default(),
        )
        .toolchain_host(bin.clone().into_os_string(), Some(empty_host.clone()))
        .recorded_with(Method::Rlimit)
        .unwrap();
        let err = refusing.take_over(&Cancel::default()).unwrap_err();
        let msg = format!("{err:?}");
        assert!(
            msg.contains("no toolchain to provision") && msg.contains("rust_default is not set"),
            "{msg}"
        );

        let no_rust_root = fixture.path().join("no-rust");
        let no_rust = Local::new(no_rust_root.clone(), BTreeMap::new(), Git::default())
            .toolchain_host(bin.into_os_string(), Some(empty_host))
            .rust(false)
            .recorded_with(Method::Rlimit)
            .unwrap();
        let t = no_rust.take_over(&Cancel::default()).unwrap();
        assert!(t.replaced && t.generation == Some(2), "{t:?}");
        let toolchain = no_rust.toolchain_dir().unwrap();
        assert_eq!(toolchain, no_rust_root.join("toolchain.2"));
        assert!(toolchain.is_dir());
        assert_eq!(std::fs::read_dir(&toolchain).unwrap().count(), 0);
    }

    /// BUILD-19: a proving executor keeps its roots unless a record it cannot prove
    /// empty names one of them; a record whose roots are of an older generation, already
    /// replaced, changes nothing. A record the takeover handled is gone.
    #[test]
    fn a_proving_executor_replaces_only_roots_an_unproven_record_names() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("builder");
        let local = Local::new(root.clone(), BTreeMap::new(), Git::default())
            .recorded_with(Method::Scope)
            .unwrap();
        let t = local.take_over(&Cancel::default()).unwrap();
        assert!(!t.replaced, "{t:?}");
        assert_eq!(t.generation, Some(1));
        let records = crate::exec::record::Records::new(root.join("records"));
        // A record its owner left (dropped, not removed) that proves nothing, naming
        // this generation's job directories.
        drop(
            records
                .create(record(
                    "0123456789abcdef0123456789abcdef",
                    &[&local.jobs_dir().join("j1")],
                ))
                .unwrap(),
        );
        let t = local.take_over(&Cancel::default()).unwrap();
        assert!(t.replaced && t.records == 1, "{t:?}");
        assert_eq!(local.generation(), Some(2));
        assert!(records.dead().unwrap().is_empty(), "the record is handled");
        // One naming only the replaced generation's roots.
        drop(
            records
                .create(record(
                    "fedcba9876543210fedcba9876543210",
                    &[&root.join("jobs.1/j1")],
                ))
                .unwrap(),
        );
        let t = local.take_over(&Cancel::default()).unwrap();
        assert!(!t.replaced && t.records == 1, "{t:?}");
        // A record of a live process (an outgoing builder's) is left alone.
        let live = records
            .create(record(
                "00112233445566778899aabbccddeeff",
                &[&local.jobs_dir()],
            ))
            .unwrap();
        let t = local.take_over(&Cancel::default()).unwrap();
        assert!(!t.replaced && t.records == 0 && t.live == 1, "{t:?}");
        live.remove().unwrap();
        // A record that cannot be read names unknown roots: replaced.
        std::fs::write(
            root.join("records/0123456789abcdef0123456789abcdef.json"),
            b"not a record",
        )
        .unwrap();
        assert!(local.take_over(&Cancel::default()).unwrap().replaced);
        assert_eq!(local.generation(), Some(3));
    }

    /// hgl-ai#4955: the roots stay while builds may run in them. Only a command that is not
    /// proven gone and may write there asks for new ones, and only where both builders share
    /// them.
    #[test]
    fn what_another_builder_left_is_ended_and_the_roots_stay() {
        use crate::exec::record::{Container, Record, Records};
        for (method, asks) in [(Method::Scope, true), (Method::Rlimit, false)] {
            let fixture = tempfile::tempdir().unwrap();
            let root = fixture.path().join("builder");
            let local = Local::new(root.clone(), BTreeMap::new(), Git::default())
                .recorded_with(method)
                .unwrap();
            let records = Records::new(root.join("records"));
            let left = |nonce: &str, place: &Path, container: Container| {
                std::fs::create_dir_all(place).unwrap();
                let boot = crate::procs::boot_id();
                let record = Record {
                    container,
                    boot,
                    ..record(nonce, &[place])
                };
                drop(records.create(record).unwrap());
            };
            // No process has this id and token, and no cap has said that it ended.
            let unproven = || Container::Session {
                sid: Some(std::process::id()),
                leader: Some(1),
            };
            let never = Container::Session {
                sid: None,
                leader: None,
            };
            left(
                "0123456789abcdef0123456789abcdef",
                &local.jobs_dir().join("j1"),
                never,
            );
            assert!(!local.end_left(1).unwrap());
            assert_eq!(records.live().unwrap(), 0, "it never ran");
            left(
                "fedcba9876543210fedcba9876543210",
                &fixture.path().join("checkout"),
                unproven(),
            );
            assert!(!local.end_left(1).unwrap());
            assert!(local.unsettled());
            left(
                "00112233445566778899aabbccddeeff",
                &local.jobs_dir().join("j2"),
                unproven(),
            );
            assert_eq!(local.end_left(1).unwrap(), asks);
            // Asked again, as for the next build of the same process.
            assert_eq!(local.end_left(1).unwrap(), asks);
            assert_eq!(local.generation(), Some(1));
        }
    }

    /// Two builders were killed together: the look for the first one finds the command of
    /// the second one too, and nobody tells of it later.
    #[test]
    fn a_command_of_a_second_builder_that_is_gone_asks_for_new_roots_at_once() {
        use crate::exec::record::{Container, Record, Records};
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("builder");
        let local = Local::new(root.clone(), BTreeMap::new(), Git::default())
            .recorded_with(Method::Scope)
            .unwrap();
        assert!(!local.take_over(&Cancel::default()).unwrap().replaced);
        let place = local.jobs_dir().join("j1");
        std::fs::create_dir_all(&place).unwrap();
        let left = Record {
            owner: 2,
            container: Container::Session {
                sid: Some(std::process::id()),
                leader: Some(1),
            },
            boot: crate::procs::boot_id(),
            ..record("00112233445566778899aabbccddeeff", &[&place])
        };
        drop(Records::new(root.join("records")).create(left).unwrap());
        assert!(local.end_left(1).unwrap());
        assert!(local.take_over(&Cancel::default()).unwrap().replaced);
        // It is still kept, but no build uses those roots any more.
        assert!(local.unsettled());
        assert!(!local.end_left(2).unwrap());
    }

    /// Another builder can be between two commands: its slice is empty then, and it copies a
    /// fetched archive itself.
    #[test]
    fn a_start_beside_another_builder_leaves_its_archives_and_slices() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("builder");
        let mut local = Local::new(root.clone(), BTreeMap::new(), Git::default())
            .recorded_with(Method::Scope)
            .unwrap();
        let cgroups = fixture.path().join("cgroup");
        let app = cgroups.join("app.slice");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(cgroups.join("cgroup.controllers"), "").unwrap();
        let slices = app.clone();
        let stop = move |names: &[String]| {
            for name in names {
                std::fs::remove_dir_all(slices.join(name)).unwrap();
            }
        };
        let (launcher, name) =
            std::mem::take(&mut local.launcher).with_slices(cgroups, Box::new(stop));
        local.launcher = launcher;
        let slice = app.join(name);
        std::fs::create_dir_all(&slice).unwrap();
        std::fs::write(slice.join("cgroup.events"), "populated 0\n").unwrap();
        let archives = root.join("sources.1/archives");
        std::fs::create_dir_all(&archives).unwrap();
        let partial = archives.join(format!(".partial-{}-1-0", "0".repeat(64)));
        std::fs::write(&partial, b"archive").unwrap();

        let process = format!("live/process.{}.0", std::process::id() ^ 1);
        let other = crate::lock::FileLock::lock_file(&root.join(process)).unwrap();
        let start = local.take_over(&Cancel::default()).unwrap();
        assert_eq!((start.live, start.replaced), (0, false));
        assert!(partial.exists() && slice.exists());
        drop(other);
        assert!(!local.take_over(&Cancel::default()).unwrap().replaced);
        assert!(!partial.exists() && !slice.exists());
    }

    /// hgl-ai#3017
    #[test]
    fn a_kept_root_loses_the_archives_that_a_crash_cut_off() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("builder");
        let local = Local::new(root.clone(), BTreeMap::new(), Git::default())
            .recorded_with(Method::Scope)
            .unwrap();
        let archives = root.join("sources.1/archives");
        // The first start has no archive directory yet.
        assert!(!local.take_over(&Cancel::default()).unwrap().replaced);
        let sum = "0".repeat(64);
        let partial = format!(".partial-{sum}-1-0");
        // The publisher's name, but no regular file.
        std::fs::create_dir_all(archives.join(format!(".partial-{sum}-1-1"))).unwrap();
        let outside = fixture.path().join("outside");
        for file in [
            &archives.join(&partial),
            &archives.join(&sum),
            &archives.join("notes"),
            // Names that the publisher cannot make.
            &archives.join(".partial-notes"),
            &archives.join(format!(".partial-{sum}-1")),
            &archives.join(format!(".partial-{sum}-1-x")),
            &archives.join(format!(".partial-{sum}-01-0")),
            &archives.join(format!(".partial-{sum}-1-00")),
            &archives.join(format!(".partial-{sum}-{}-0", 1_u64 << 32)),
            &archives.join(format!(".partial-{sum}-1-0-0")),
            &archives.join(".partial-0-1-0"),
            &outside,
        ] {
            std::fs::write(file, b"archive").unwrap();
        }
        std::os::unix::fs::symlink(&outside, archives.join(format!(".partial-{sum}-1-2"))).unwrap();
        let names = || {
            let entries = std::fs::read_dir(&archives).unwrap();
            entries
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect::<std::collections::BTreeSet<_>>()
        };
        let all = names();

        // An outgoing builder may still publish.
        let records = crate::exec::record::Records::new(root.join("records"));
        let live = records
            .create(record("00112233445566778899aabbccddeeff", &[&root]))
            .unwrap();
        assert!(!local.take_over(&Cancel::default()).unwrap().replaced);
        assert_eq!(names(), all);
        live.remove().unwrap();

        assert!(!local.take_over(&Cancel::default()).unwrap().replaced);
        let mut kept = all;
        assert!(kept.remove(&partial));
        assert_eq!(names(), kept);
        assert_eq!(std::fs::read(&outside).unwrap(), b"archive");
    }

    #[test]
    fn a_kept_job_only_preserves_its_own_generation() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("builder");
        for k in [1, 2] {
            for name in ["fetch", "toolchain", "jobs"] {
                std::fs::create_dir_all(root.join(format!("{name}.{k}"))).unwrap();
            }
            std::fs::write(generation_lock(&root, k), []).unwrap();
        }
        std::fs::create_dir(root.join("jobs.1/held")).unwrap();
        write_generation(&root, 3).unwrap();
        let local = Local::new(root.clone(), BTreeMap::new(), Git::default())
            .recorded_with(Method::Scope)
            .unwrap();
        local
            .clean_older(&std::collections::BTreeSet::from(["held".into()]))
            .unwrap();
        for name in ["fetch", "toolchain", "jobs"] {
            assert!(root.join(format!("{name}.1")).exists());
            assert!(!root.join(format!("{name}.2")).exists());
        }
        assert!(root.join("jobs.1/held").exists());
        assert!(generation_lock(&root, 1).exists());
        assert!(!generation_lock(&root, 2).exists());
    }

    /// BUILD-19: cleanup removes this generation's job directories and older generations
    /// as a whole, but what an outgoing builder keeps (hgl-ai#1122), and never a newer
    /// generation: a former holder's cleanup that survives cannot reach its successor's
    /// job directories. `clones/` is `build shell`'s and stays.
    #[test]
    fn cleanup_removes_older_generations_and_never_a_newer_one() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("builder");
        let older = [
            "fetch.1/cargo",
            "toolchain.1/toolchains",
            "stepcache.1/cargo",
            "sources.1/archives",
        ];
        let newer = [
            "jobs.3/next",
            "clone.3/demo",
            "fetch.3/cargo",
            "toolchain.3",
            "sources.3",
        ];
        for dir in [
            "jobs/old",
            "jobs.1/a",
            "jobs.1/b",
            "clone.1/demo",
            "jobs.2/c",
            "clones/demo",
            "sources/archives",
        ]
        .iter()
        .chain(&older)
        .chain(&newer)
        {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        // A fetched file its fetcher left without write permission (hgl-ai#863).
        let locked = root.join("fetch.1/cargo/registry");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(locked.join("crate"), "x").unwrap();
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).unwrap();
        write_generation(&root, 2).unwrap();
        let local = Local::new(root.clone(), BTreeMap::new(), Git::default())
            .recorded_with(Method::Scope)
            .unwrap();
        assert_eq!(local.sources_dir(), root.join("sources.2"));
        assert_eq!(local.fetch_dir(), Some(root.join("fetch.2")));
        assert_eq!(
            local.toolchain_dir(),
            None,
            "a proving lane uses the account's rustup home"
        );
        let keep = std::collections::BTreeSet::from(["b".to_owned()]);
        local.clean_all(&keep).unwrap();
        let exists = |p: &str| root.join(p).exists();
        assert!(!exists("jobs") && !exists("jobs.1/a") && !exists("jobs.2/c"));
        assert!(
            exists("jobs.1/b") && exists("clone.1/demo") && exists("fetch.1/cargo"),
            "kept for the outgoing builder"
        );
        assert!(exists("jobs.2") && exists("clones/demo") && exists("sources/archives"));
        assert!(
            newer.iter().all(|d| exists(d)),
            "a newer generation is not reached"
        );
        local.clean_all(&Default::default()).unwrap();
        assert!(!exists("jobs.1") && !exists("clone.1"));
        assert!(older.iter().all(|d| !exists(d)), "older lane roots go");
        assert!(newer.iter().all(|d| exists(d)) && exists("clones/demo"));
    }

    /// hgl-ai#1963: `sources_dir` already selects `sources` or `sources.<n>`, so
    /// `archive_dir(&self.sources_dir())` must not append a second `sources` segment.
    #[test]
    fn sources_archive_dir_does_not_double_sources_segment() {
        let fixture = tempfile::tempdir().unwrap();
        let plain_root = fixture.path().join("plain");
        let plain = Local::new(plain_root.clone(), BTreeMap::new(), Git::default());
        let plain_archives = super::super::source::archive_dir(&plain.sources_dir()).unwrap();
        assert_eq!(plain_archives, plain_root.join("sources/archives"));
        assert!(!plain_root.join("sources/sources").exists());

        let lane_root = fixture.path().join("lane");
        write_generation(&lane_root, 2).unwrap();
        let lane = Local::new(lane_root.clone(), BTreeMap::new(), Git::default())
            .recorded_with(Method::Scope)
            .unwrap();
        let lane_archives = super::super::source::archive_dir(&lane.sources_dir()).unwrap();
        assert_eq!(lane_archives, lane_root.join("sources.2/archives"));
        assert!(!lane_root.join("sources.2/sources").exists());
    }

    crate::integration_items!("src_exec_local_tests.rs");

    /// hgl-ai#778 r3 F2: a replacing takeover beside an outgoing builder: the outgoing
    /// generation's roots (its clone, used by its slot-backed build between commands)
    /// stay while that process holds the generation, and go at the next cleanup after.
    #[test]
    fn an_older_generation_in_use_is_kept_until_its_process_ends() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("builder");
        let outgoing = Local::new(root.clone(), BTreeMap::new(), Git::default())
            .recorded_with(Method::Rlimit)
            .unwrap();
        std::fs::create_dir_all(outgoing.clones_dir().join("demo")).unwrap();
        let old_clone = outgoing.clones_dir();
        let successor = Local::new(root.clone(), BTreeMap::new(), Git::default())
            .toolchain_host(root.join("no-tools").into_os_string(), None)
            .recorded_with(Method::Rlimit)
            .unwrap();
        assert!(successor.take_over(&Cancel::default()).unwrap().replaced);
        let e = successor.clean_all(&Default::default()).unwrap_err();
        assert!(format!("{e:?}").contains("generation 1"), "{e:?}");
        assert!(
            old_clone.join("demo").is_dir(),
            "the outgoing builder's clone stays"
        );
        drop(outgoing);
        successor.clean_all(&Default::default()).unwrap();
        assert!(!old_clone.exists());
        assert!(!root.join("generation.1.lock").exists());
    }

    /// hgl-ai#778 r3 7180 F2: `seatbelt-probe fetch` (doctor) probes the lane's current
    /// generation: its fetch cache and step cache, and its own rustup home once there.
    #[test]
    fn the_probe_reads_the_lanes_current_roots() {
        let fixture = tempfile::tempdir().unwrap();
        let builder = fixture.path().join("builder");
        assert!(lane_probe_roots(&builder).is_none(), "no lane yet");
        write_generation(&builder, 3).unwrap();
        let roots = lane_probe_roots(&builder).unwrap();
        assert_eq!(roots.fetch, builder.join("fetch.3"));
        assert_eq!(roots.cache, builder.join("stepcache.3"));
        std::fs::create_dir_all(builder.join("toolchain.3")).unwrap();
        let roots = lane_probe_roots(&builder).unwrap();
        assert_eq!(
            roots.rustup_home,
            Some(builder.join("toolchain.3").canonicalize().unwrap())
        );
    }

    #[test]
    fn console_foreground_keeps_host_execution_and_service_steps_require_the_profile() {
        assert_eq!(
            MacStepMode::select(true, true, || Ok(true)).unwrap(),
            MacStepMode::ConsoleUser
        );
        assert_eq!(
            MacStepMode::select(true, true, || Ok(false)).unwrap(),
            MacStepMode::MultiUser
        );
        assert_eq!(
            MacStepMode::select(true, false, || panic!("daemon job")).unwrap(),
            MacStepMode::MultiUser
        );
        assert_eq!(
            MacStepMode::select(false, true, || panic!(
                "confined seat cannot stat the console"
            ))
            .unwrap(),
            MacStepMode::Inherited
        );
        assert!(
            MacStepMode::select(true, true, || Err(std::io::Error::other(
                "unknown console owner"
            )))
            .is_err()
        );
    }

    #[test]
    fn foreground_steps_read_git_mirrors_without_a_grant_to_job_scratch() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path();
        let ws = Workspace {
            src: root.join("src").display().to_string(),
            build: root.join("build").display().to_string(),
            tmp: root.join("tmp").display().to_string(),
            job: None,
            clone: None,
            base_sha: None,
            slot: false,
        };
        let mirrors = PathBuf::from(ws.git_dependency_dir());
        std::fs::create_dir_all(&mirrors).unwrap();
        let local = Local::new(root.join("builder"), BTreeMap::new(), Git::default());
        let mut grants = Vec::new();
        local
            .grant_step_paths(&ws, None, |path, write| {
                grants.push((path.to_path_buf(), write));
                Ok(())
            })
            .unwrap();
        assert_eq!(grants, [(PathBuf::from(ws.build), true), (mirrors, false)]);
    }

    #[test]
    fn builder_steps_drop_service_sdk_defaults_and_keep_explicit_paths() {
        let ws = Workspace {
            src: ".".into(),
            build: "build".into(),
            tmp: "scratch".into(),
            job: Some("job".into()),
            clone: None,
            base_sha: None,
            slot: false,
        };
        let mut step = StepSpec {
            cxx_seed: None,
            name: "sdk".into(),
            cwd: ".".into(),
            script: "true".into(),
            env: Vec::new(),
            mem_bytes: 1 << 30,
            time: Duration::from_secs(10),
            address_limit: true,
            pooled: false,
            macos_debug: false,
            limit_slice: false,
            track_profile: false,
            slice: Default::default(),
            scratch: None,
            cargo: None,
        };
        for key in ["HGL_HGRAPH_SDK", "HGL_HGRAPH_DEPS", "HGL_AI_HGRAPH_TAG"] {
            let cmd = direct_step(&ws, &step);
            assert!(
                cmd.get_envs()
                    .any(|(name, value)| name == key && value.is_none())
            );
            step.env.push((key.to_owned(), "selected".into()));
            let explicit = direct_step(&ws, &step);
            assert!(explicit.get_envs().any(
                |(name, value)| name == key && value == Some(std::ffi::OsStr::new("selected"))
            ));
        }
        let cmd = direct_step(&ws, &step);
        for key in crate::cache::RUST_WRAPPERS {
            assert!(cmd.get_envs().any(|(k, v)| k == key && v.is_none()));
        }
        step.env.push(("CCACHE_MAXSIZE".into(), "32G".into()));
        assert!(
            !direct_step(&ws, &step)
                .get_envs()
                .any(|(k, v)| { k.as_encoded_bytes().starts_with(b"CCACHE_") && v.is_none() })
        );
        step.env.push((ccache::TOOL_ENV.into(), "ccache".into()));
        let cmd = direct_step(&ws, &step);
        for (key, _) in std::env::vars_os() {
            if key.as_encoded_bytes().starts_with(b"CCACHE_") && key != "CCACHE_MAXSIZE" {
                assert!(cmd.get_envs().any(|(k, v)| k == key && v.is_none()));
            }
        }
        assert!(
            cmd.get_envs()
                .any(|(k, v)| k == "CCACHE_MAXSIZE" && v == Some(std::ffi::OsStr::new("32G")))
        );
    }

    #[test]
    fn only_a_build_kept_apart_has_downloads_of_its_own_until_its_cleanup() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().canonicalize().unwrap();
        let local = Local::new(dir.join("service"), BTreeMap::new(), Git::default());
        let ws = |id: &str| Workspace {
            src: dir.join("src").display().to_string(),
            build: dir.join("build").join(id).display().to_string(),
            tmp: dir.join("tmp").join(id).display().to_string(),
            job: Some(dir.display().to_string()),
            clone: None,
            base_sha: None,
            slot: true,
        };
        let (own, other) = (ws("own"), ws("other"));
        local.keep_apart(&own).unwrap();
        let downloads = Path::new(&own.build).join("downloads");
        assert!(downloads.is_dir());
        assert_eq!(local.apart(&own), Some(downloads.clone()));
        assert_eq!(local.apart(&other), None);
        local.cleanup(&own).unwrap();
        assert!(!downloads.exists());
        assert_eq!(local.apart(&own), None);
    }

    #[test]
    fn supervisor_task_cargo_paths_win_in_each_macos_step_mode() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let ws = Workspace {
            src: root.display().to_string(),
            build: root.join("build").display().to_string(),
            tmp: root.display().to_string(),
            job: None,
            clone: None,
            base_sha: None,
            slot: false,
        };
        let step = StepSpec {
            cxx_seed: None,
            limit_slice: false,
            track_profile: false,
            slice: Default::default(),
            scratch: None,
            cargo: Some(CargoPaths::Task {
                home: root.join("cargo-home"),
            }),
            name: "task-cargo".into(),
            cwd: ".".into(),
            env: vec![
                ("CARGO_HOME".into(), "recipe-cargo-home".into()),
                (
                    "CARGO_BUILD_BUILD_DIR".into(),
                    root.join("build/intermediates").display().to_string(),
                ),
            ],
            script: "true".into(),
            mem_bytes: 1 << 30,
            time: Duration::from_secs(10),
            address_limit: true,
            pooled: false,
            macos_debug: false,
        };
        for mode in [
            MacStepMode::MultiUser,
            MacStepMode::Inherited,
            MacStepMode::ConsoleUser,
        ] {
            let cmd = match mode {
                MacStepMode::MultiUser => {
                    let mut cmd = Command::new("/usr/bin/env");
                    let launcher_paths = [("CARGO_HOME".into(), "builder-cargo-home".into())];
                    step_environment(&mut cmd, &step, &launcher_paths, None, None).unwrap();
                    cmd.current_dir(&root);
                    cmd
                }
                MacStepMode::Inherited => {
                    inherited_step(&step, &root, &root, None, None, None).unwrap()
                }
                MacStepMode::ConsoleUser => direct_step(&ws, &step),
            };
            for (name, expected) in [
                ("CARGO_HOME", root.join("cargo-home")),
                ("CARGO_BUILD_BUILD_DIR", root.join("build/intermediates")),
            ] {
                let actual = if mode == MacStepMode::ConsoleUser {
                    cmd.get_envs()
                        .find_map(|(key, value)| if key == name { value } else { None })
                } else {
                    let prefix = format!("{name}=");
                    cmd.get_args()
                        .filter_map(|arg| arg.to_str()?.strip_prefix(&prefix))
                        .last()
                        .map(std::ffi::OsStr::new)
                };
                assert_eq!(
                    actual,
                    Some(expected.as_os_str()),
                    "{}: {name}",
                    mode.label()
                );
            }
        }
    }

    /// hgl-ai#4609: a step finds Apple's real compiler before `/usr/bin/cc`, and a recipe
    /// can still name another SDK.
    #[test]
    fn a_step_has_the_real_compiler_and_its_sdk() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("usr/bin")).unwrap();
        std::fs::create_dir_all(root.join("SDKs/MacOSX.sdk")).unwrap();
        for name in ["cc", "clang"] {
            let program = root.join("usr/bin").join(name);
            std::fs::write(&program, "").unwrap();
            let run = std::os::unix::fs::PermissionsExt::from_mode(0o755);
            std::fs::set_permissions(program, run).unwrap();
        }
        let tools = crate::cache::apple::at(&root).unwrap();
        let step = StepSpec {
            cxx_seed: None,
            limit_slice: false,
            track_profile: false,
            slice: Default::default(),
            scratch: None,
            cargo: None,
            name: "compile".into(),
            cwd: ".".into(),
            env: vec![("SDKROOT".into(), "recipe".into())],
            script: "true".into(),
            mem_bytes: 1 << 30,
            time: Duration::from_secs(10),
            address_limit: true,
            pooled: false,
            macos_debug: false,
        };
        let mut sdk_command = Command::new("/usr/bin/env");
        step_environment(&mut sdk_command, &step, &[], None, Some(&tools)).unwrap();
        let args: Vec<_> = sdk_command
            .get_args()
            .map(|a| a.to_str().unwrap())
            .collect();
        let sdks: Vec<_> = args.iter().filter(|a| a.starts_with("SDKROOT=")).collect();
        let own = format!("SDKROOT={}", tools.sdk.display());
        assert_eq!(sdks, [&own.as_str(), &"SDKROOT=recipe"]);
        let path = tools.path(&std::env::var_os("PATH").unwrap()).unwrap();
        assert!(args.contains(&format!("PATH={}", path.display()).as_str()));
    }

    /// hgl-ai#4609: a unit's packages can be anywhere in its checkout.
    #[test]
    fn a_fetch_reads_the_whole_checkout_and_nothing_beside_it() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let checkout = root.join("tree/src");
        std::fs::create_dir_all(checkout.join("units/demo")).unwrap();
        let layout = crate::cache::fetch_layout_at(&root.join("fetch")).unwrap();
        let child = FetchChild {
            home: &root.join("home"),
            checkout: &checkout,
            layout: &layout,
            run: &layout.runs.join("one"),
            rustup_home: None,
            cargo: None,
        };
        let reads = child.readable("".as_ref());
        assert_eq!(reads, [checkout.clone(), root.join("fetch/control")]);
    }

    /// Rust's own installer can have the account's `.local` or `.cargo` as its prefix.
    #[test]
    fn a_fetch_reads_no_other_file_in_the_prefix_of_a_plain_rust() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let (home, checkout) = (root.join("home"), root.join("tree/src"));
        std::fs::create_dir_all(&checkout).unwrap();
        let layout = crate::cache::fetch_layout_at(&root.join("fetch")).unwrap();
        for (prefix, private) in [(".local", "share/keys"), (".cargo", "credentials.toml")] {
            let prefix = home.join(prefix);
            for dir in ["bin", "lib/rustlib", "share"] {
                std::fs::create_dir_all(prefix.join(dir)).unwrap();
            }
            let cargo = prefix.join("bin/cargo");
            for file in [&cargo, &prefix.join(private)] {
                std::fs::write(file, "").unwrap();
            }
            let child = FetchChild {
                home: &home,
                checkout: &checkout,
                layout: &layout,
                run: &layout.runs.join("one"),
                rustup_home: None,
                cargo: Some(&cargo),
            };
            let reads = child.readable("".as_ref());
            let read = |path: &Path| reads.iter().any(|dir| path.starts_with(dir));
            assert!(
                read(&cargo) && read(&prefix.join("lib/rustlib")),
                "{reads:?}"
            );
            assert!(!read(&prefix.join(private)), "{reads:?}");
        }
    }

    #[test]
    fn multi_user_task_cargo_grants_are_separate_from_builder_leases() {
        let fixture = tempfile::tempdir().unwrap();
        let task = fixture.path().join("task");
        let home = task.join("cargo-home");
        std::fs::create_dir_all(&home).unwrap();
        let build = task.join("build");
        let output = fixture.path().join("custom-build-dir");
        let ws = Workspace {
            src: task.display().to_string(),
            build: output.display().to_string(),
            tmp: task.display().to_string(),
            job: None,
            clone: None,
            base_sha: None,
            slot: false,
        };
        let local = Local::new(fixture.path().into(), BTreeMap::new(), Git::default());
        let mut grants = Vec::new();
        local
            .grant_step_paths(
                &ws,
                Some(&CargoPaths::Task { home: home.clone() }),
                |path, write| {
                    assert!(path.is_dir());
                    grants.push((path.to_owned(), write));
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(grants, [(output, true), (home, true)]);
        let mut lease_grant = None;
        let slot = local.cargo_cache_dir().join("slot");
        let job = Workspace {
            job: Some(task.display().to_string()),
            ..ws
        };
        local
            .grant_step_paths(
                &job,
                Some(&CargoPaths::BuilderLease(slot.clone())),
                |path, write| {
                    lease_grant = Some((path.to_owned(), write));
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(lease_grant, Some((slot, true)));
        let error = local
            .grant_step_paths(&job, Some(&CargoPaths::BuilderLease(build)), |_, _| {
                panic!("a task directory is not a builder lease")
            })
            .unwrap_err();
        assert_eq!(error.to_string(), "unexpected Cargo lease directory");
    }

    #[test]
    fn foreground_grants_create_the_build_dir_and_skip_absent_sdk_prefixes() {
        let fixture = tempfile::tempdir().unwrap();
        let sdk = fixture.path().join("installed");
        std::fs::create_dir(&sdk).unwrap();
        let build = fixture.path().join("build");
        let ws = Workspace {
            src: fixture.path().display().to_string(),
            build: build.display().to_string(),
            tmp: fixture.path().display().to_string(),
            job: None,
            clone: None,
            base_sha: None,
            slot: false,
        };
        let local = Local::new(
            fixture.path().into(),
            BTreeMap::from([
                (
                    "absent".into(),
                    fixture.path().join("absent").display().to_string(),
                ),
                ("installed".into(), sdk.display().to_string()),
            ]),
            Git::default(),
        );
        let mut grants = Vec::new();
        local
            .grant_step_paths(&ws, None, |p, write| {
                assert!(p.is_dir());
                grants.push((p.to_owned(), write));
                Ok(())
            })
            .unwrap();
        assert_eq!(grants, [(build, true), (sdk, false)]);
    }

    #[test]
    fn profiled_dependency_fetch_is_an_infrastructure_refusal() {
        for tail in [
            "error: failed to download `dep v1.2.3`\nCaused by: attempting to make an HTTP request, but --offline was specified",
            "error: failed to get dep as a dependency\nCaused by: Could not resolve host: index.crates.io",
            "error: no matching package named dep found\nAs a reminder, you are using offline mode (--offline)",
        ] {
            assert!(cargo_fetch_unavailable(tail));
        }
        for tail in [
            "error: expected a semicolon",
            "a network unit test: Permission denied",
            "download of dep failed checksum verification",
        ] {
            assert!(!cargo_fetch_unavailable(tail));
        }
    }

    #[test]
    fn builder_step_reason_bounds_and_redacts_the_command_error() {
        let log = tempfile::NamedTempFile::new().unwrap();
        let secret = format!("ghp_{}", "a".repeat(36));
        std::fs::write(
            log.path(),
            format!(
                "{}\ntool denied {secret}\x1b {}",
                "x".repeat(5100),
                "z".repeat(800)
            ),
        )
        .unwrap();
        let message = step_diagnostic(&diagnostic_tail(log.path()));
        assert!(message.starts_with("Seatbelt builder-step: tool denied [redacted]"));
        assert!(!message.contains(&secret) && !message.contains('\x1b'));
        assert!(message.len() < 420);
    }

    /// hgl-ai#1321: a worktree job reads a git directory (itself, or a worktree root's
    /// `.git`) or a git bundle; never a path through a link, a file of another kind, a
    /// path that is no host path, or a bundle of another format.
    #[test]
    fn a_worktree_source_is_a_plain_git_directory_or_bundle() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let at = |rel: &str| root.join(rel).display().to_string();
        let git_dir = |rel: &str| {
            let d = root.join(rel);
            std::fs::create_dir_all(d.join("objects")).unwrap();
            std::fs::write(d.join("HEAD"), "ref: refs/heads/main\n").unwrap();
            d
        };
        // A bare git directory, and the  of a worktree root named by the root.
        let bare = git_dir("snap.git");
        assert_eq!(
            worktree_source(&at("snap.git")).unwrap(),
            bare.display().to_string()
        );
        let dot_git = git_dir("tree/.git");
        assert_eq!(
            worktree_source(&at("tree")).unwrap(),
            dot_git.display().to_string()
        );
        // A bundle file of git's own format, whatever its size within the bound.
        std::fs::write(root.join("s.bundle"), "# v3 git bundle\n\n").unwrap();
        std::fs::write(root.join("v2.bundle"), "# v2 git bundle\n\n").unwrap();
        assert_eq!(worktree_source(&at("s.bundle")).unwrap(), at("s.bundle"));
        worktree_source(&at("v2.bundle")).unwrap();
        // Not a bundle: another format, a short file, another name.
        std::fs::write(root.join("x.bundle"), "#!/bin/sh\nid\n").unwrap();
        std::fs::write(root.join("short.bundle"), "# v2").unwrap();
        std::fs::write(root.join("s.txt"), "# v3 git bundle\n\n").unwrap();
        for bad in ["x.bundle", "short.bundle", "s.txt"] {
            assert!(worktree_source(&at(bad)).is_err(), "{bad}");
        }
        // A directory that is no git directory, a missing path, a refused form.
        std::fs::create_dir(root.join("plain")).unwrap();
        for bad in [
            at("plain"),
            at("missing"),
            "relative".into(),
            "/a/../b".into(),
        ] {
            assert!(worktree_source(&bad).is_err(), "{bad}");
        }
        // A git directory missing its objects, or whose  is a directory.
        std::fs::create_dir_all(root.join("half.git")).unwrap();
        std::fs::write(root.join("half.git/HEAD"), "x").unwrap();
        std::fs::create_dir_all(root.join("odd.git/HEAD")).unwrap();
        std::fs::create_dir_all(root.join("odd.git/objects")).unwrap();
        for bad in ["half.git", "odd.git"] {
            assert!(worktree_source(&at(bad)).is_err(), "{bad}");
        }
    }

    /// hgl-ai#1321: no link on the way to a worktree source is followed (a link could lead
    /// to a repository the requester may not name), at any component and at the end.
    #[cfg(unix)]
    #[test]
    fn a_worktree_source_through_a_link_is_refused() {
        use std::os::unix::fs::symlink;
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let real = root.join("real.git");
        std::fs::create_dir_all(real.join("objects")).unwrap();
        std::fs::write(real.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(root.join("r.bundle"), "# v2 git bundle\n\n").unwrap();
        let other = root.join("other");
        std::fs::create_dir(&other).unwrap();
        worktree_source(&real.display().to_string()).unwrap();
        // The end of the path is a link, to a directory or a file.
        symlink(&real, root.join("to-dir.git")).unwrap();
        symlink(root.join("r.bundle"), root.join("to-file.bundle")).unwrap();
        // A middle component is a link.
        symlink(&root, other.join("up")).unwrap();
        // The parts of a git directory are links.
        let hollow = root.join("hollow.git");
        std::fs::create_dir(&hollow).unwrap();
        symlink(real.join("HEAD"), hollow.join("HEAD")).unwrap();
        symlink(real.join("objects"), hollow.join("objects")).unwrap();
        for bad in [
            root.join("to-dir.git"),
            root.join("to-file.bundle"),
            other.join("up/real.git"),
            hollow,
        ] {
            let e = worktree_source(&bad.display().to_string()).unwrap_err();
            assert!(e.contains("worktree source"), "{e}");
        }
        // A worktree root whose  is a link to a repository elsewhere.
        let tree = root.join("tree");
        std::fs::create_dir(&tree).unwrap();
        symlink(&real, tree.join(".git")).unwrap();
        assert!(worktree_source(&tree.display().to_string()).is_err());
    }
}
