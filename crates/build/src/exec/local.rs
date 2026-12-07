//! This host: steps run as `sh -c RUN` under `hgl-ai cap` (memory and time), checkouts
//! under `<work_root>/builder/`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use hgl_ai_cap::{CapCommand, CapSpec};
use hgl_ai_proto::build::Platform;
use hgl_ai_tree::Git;

use super::{
    ARTIFACT_FILES, ARTIFACT_LIMIT, Cancel, CargoPaths, Checkout, Executor, HostError, HostOps,
    Out, Prep, Probe, StepRun, StepSpec, Workspace, checkout, expand_vars, remove_job, wildcard,
};

pub struct Local {
    platform: Platform,
    /// `<work_root>/builder`: clones and job directories.
    root: PathBuf,
    sdk: BTreeMap<String, String>,
    git: Git,
    require_seatbelt: bool,
    /// The source directories claimed for live builds, by build directory
    /// (hgl-ai#636): each lock is held until the build's cleanup, or its process ends.
    source_holds: std::sync::Mutex<Vec<(String, super::source::Hold)>>,
}

impl Local {
    pub fn new(root: PathBuf, sdk: BTreeMap<String, String>, git: Git) -> Local {
        Local {
            platform: Platform::current().unwrap_or(Platform::Linux),
            root,
            sdk,
            git,
            require_seatbelt: false,
            source_holds: Default::default(),
        }
    }

    pub fn require_seatbelt(mut self, required: bool) -> Self {
        self.require_seatbelt = required;
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn profiled_step(
        &self,
        ws: &Workspace,
        step: &StepSpec,
        log: &Path,
        cancel: &Cancel,
        cap: CapSpec,
    ) -> std::io::Result<StepRun> {
        use hgl_ai_seatbelt::{Launch, service_home};
        let home = service_home()?;
        // Only the supervisor knows the grant roots. A recipe's cwd and env may
        // select paths inside them but must never widen the profile.
        let work = Path::new(ws.job.as_ref().unwrap_or(&ws.src));
        let scratch = if ws.job.is_some() {
            work
        } else {
            Path::new(&ws.tmp)
        };
        // run_capped gives the step `log` as stdout and stderr.
        let mut run = Launch::builder_step(work, scratch, &home, log)?;
        self.grant_step_paths(ws, step.cargo.as_ref(), |path, write| {
            run.grant(path, write).map(drop)
        })?;
        // Recipe variables reach only env inside the sandbox, never the launcher
        // or dynamic loader. Drop the daemon's credentials before starting sh.
        let mut cmd = run.command("/usr/bin/env")?;
        step_environment(&mut cmd, step, &run.env)?;
        let src = Path::new(&ws.src).canonicalize()?;
        let cwd = src.join(&step.cwd).canonicalize()?;
        if !cwd.starts_with(&src) || !src.starts_with(work.canonicalize()?) {
            return Err(std::io::Error::other("step cwd outside checkout"));
        }
        cmd.current_dir(cwd);
        let mut result = run_capped(&cmd, cap, log, cancel);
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
        for sdk in self.sdk.keys().filter_map(|k| self.sdk(k)) {
            if Path::new(&sdk).try_exists()? {
                grant(Path::new(&sdk), false)?;
            }
        }
        Ok(())
    }

    fn cargo_cache_dir(&self) -> PathBuf {
        self.root.join("cargo-cache").join(self.platform.as_str())
    }

    /// How this host's macOS steps for `ws` run.
    fn mac_mode(&self, ws: &Workspace) -> std::io::Result<MacStepMode> {
        let foreground = ws.job.is_none() && !self.require_seatbelt;
        let needs_profile = hgl_ai_seatbelt::needs_profile(self.require_seatbelt)?;
        MacStepMode::select(
            needs_profile,
            foreground,
            hgl_ai_seatbelt::is_console_developer,
        )
    }

    /// The fetch phase of profiled steps (hgl-ai#555, #559 invariants A): every fetcher
    /// a child under the fetch profile in a fresh run directory, the directories steps
    /// link to made the same way, then the steps' Cargo home linked to them. Other modes
    /// have the network they need.
    fn profiled_fetch(
        &self,
        ws: &Workspace,
        cargo: Option<&CargoPaths>,
        sources: &[crate::recipe::Source],
        log_dir: &Path,
        cancel: &Cancel,
    ) -> Result<Vec<(String, String)>, String> {
        let home = hgl_ai_seatbelt::service_home().map_err(|e| e.to_string())?;
        let layout =
            hgl_ai_seatbelt::fetch_layout(&home).map_err(|e| format!("the fetch cache: {e}"))?;
        let src = PathBuf::from(&ws.src);
        let tools = super::fetch::Tools {
            cargo: find_on_path("cargo"),
            npm: find_on_path("npm"),
        };
        // The checkout's pinned toolchain, installed here, unconfined and as the builder
        // user, so that no step's profile needs to write the rustup home (hgl-ai#703).
        let rustup_home = hgl_ai_seatbelt::fetch_env::rustup_home(&home);
        let path = std::env::var_os("PATH").unwrap_or_default();
        let ensure = super::toolchain::Ensure {
            src: &src,
            cargo: tools.cargo.as_deref(),
            home: &home,
            rustup_home: rustup_home.as_deref(),
            path: &path,
            root: &layout.root,
            log_dir,
        };
        super::toolchain::ensure(&ensure, cancel)?;
        // Resolved once, outside the profile, from a directory with no toolchain file
        // (hgl-ai#611), where a Cargo fetch is planned; a rustup proxy without a default
        // stops here, named. Every fetch launch grants this one rustup home and its
        // children name it (hgl-ai#617).
        let cargo_fetch = std::fs::symlink_metadata(src.join("Cargo.lock")).is_ok();
        let rust = match tools.cargo.as_ref().filter(|_| cargo_fetch) {
            Some(cargo) => hgl_ai_seatbelt::fetch_env::resolve_rust(
                &home,
                rustup_home,
                cargo,
                &std::env::var_os("PATH").unwrap_or_default(),
                &layout.root,
                hgl_ai_seatbelt::fetch_env::RESOLVE_LIMIT,
            )
            .map_err(|e| format!("cargo: {e}"))?,
            None => hgl_ai_seatbelt::fetch_env::Rust {
                rustup_home,
                toolchain: None,
            },
        };
        let paths = super::fetch::Paths {
            src: src.clone(),
            layout: layout.clone(),
            rust,
        };
        let fetches = super::fetch::plan(&paths, &tools)?;
        // A fresh fetch profile for every child, scoped to its run directory; its
        // scratch is kept and goes with the run directory (A3).
        let mut runner = |cmd: &Command, log: &Path, run: &Path| {
            let rustup_home = paths.rust.rustup_home.as_deref();
            let launched = hgl_ai_seatbelt::fetch_launch(&home, &src, &layout, run, rustup_home)
                .and_then(|launch| launch.wrap(cmd).map(|w| (launch, w)));
            match launched {
                Ok((launch, wrapped)) => {
                    let r = run_capped_piped(&wrapped, fetch_cap(), log, cancel);
                    launch.keep_scratch();
                    r
                }
                Err(e) => StepRun {
                    error: Some(format!("Seatbelt fetch: {e}")),
                    ..StepRun::default()
                },
            }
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
        let step_home = step_cargo_home(&hgl_ai_seatbelt::builder_cache(&home), cargo);
        super::fetch::link_step_cargo_home(&step_home, &layout.cargo)?;
        // Recipe sources (hgl-ai#636): each child under a fetch profile that grants
        // only its run directory, the download with network and the extraction without.
        let tools = super::source::Tools {
            curl: "/usr/bin/curl".into(),
            tar: "/usr/bin/tar".into(),
            profiled: true,
            limits: super::source::LIMITS,
        };
        let mut source_runner = |cmd: &Command, log: &Path, run: &Path, phase| {
            let network = phase == super::source::Phase::Download;
            let launched = hgl_ai_seatbelt::source_launch(run, network)
                .and_then(|launch| launch.wrap(cmd).map(|w| (launch, w)));
            match launched {
                Ok((launch, wrapped)) => {
                    let r = run_capped_piped(&wrapped, fetch_cap(), log, cancel);
                    launch.keep_scratch();
                    r
                }
                Err(e) => StepRun {
                    error: Some(format!("Seatbelt fetch: {e}")),
                    ..StepRun::default()
                },
            }
        };
        super::source::stage(
            sources,
            &super::source::Store::Shared(&layout.sources),
            &tools,
            &mut runs,
            log_dir,
            cancel,
            &mut source_runner,
        )
    }

    /// Recipe sources (hgl-ai#636) where steps run unconfined: the same staging, its
    /// children unconfined. A step could change a shared tree, so the verified archives
    /// are cached under `<root>/sources/` and each build extracts its own copy into a
    /// directory it claims in `<build>/hgl-ai-sources/`, kept until its cleanup.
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
            limits: super::source::LIMITS,
        };
        let archives = super::source::archive_dir(&self.root)?;
        // This build's own directory, beside any other build sharing the build directory.
        let claim = super::source::claim(&Path::new(&ws.build).join("hgl-ai-sources"))?;
        let mut runner = |cmd: &Command, log: &Path, _: &Path, _| {
            run_capped_piped(cmd, fetch_cap(), log, cancel)
        };
        let staged = super::source::stage(
            sources,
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
        self.source_holds
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((ws.build.clone(), claim.hold));
        Ok(staged)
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
) -> std::io::Result<()> {
    cmd.arg("-i");
    for name in ["PATH", "LANG", "LC_ALL", "DEVELOPER_DIR"] {
        if let Some(val) = std::env::var_os(name) {
            let mut pair = std::ffi::OsString::from(format!("{name}="));
            pair.push(val);
            cmd.arg(pair);
        }
    }
    for (key, value) in &step.env {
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
    for (key, value) in task_environment(step) {
        cmd.arg(format!("{key}={value}"));
    }
    cmd.args(["/bin/sh", "-c", &step.script]);
    Ok(())
}

fn inherited_step(step: &StepSpec, cwd: &Path, tmp: &Path) -> std::io::Result<Command> {
    let mut paths = ["HOME", "CARGO_HOME", "RUSTUP_HOME"]
        .into_iter()
        .filter_map(|key| std::env::var_os(key).map(|val| (key.into(), val)))
        .collect::<Vec<_>>();
    paths.push(("TMPDIR".into(), tmp.as_os_str().to_owned()));
    let mut cmd = Command::new("/usr/bin/env");
    step_environment(&mut cmd, step, &paths)?;
    cmd.current_dir(cwd);
    Ok(cmd)
}

fn direct_step(ws: &Workspace, step: &StepSpec) -> Command {
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c")
        .arg(&step.script)
        .current_dir(Path::new(&ws.src).join(&step.cwd))
        .envs(step.env.iter().map(|(key, value)| (key, value)))
        .envs(task_environment(step));
    cmd
}

/// Pin the root and each directory before enumerating or opening an artifact.
fn artifact_directory(ws: &Workspace, dir: &Path) -> std::io::Result<std::os::fd::OwnedFd> {
    use rustix::fs::{Mode, OFlags, open, openat};
    let roots = [&ws.src, &ws.build, &ws.tmp];
    let (root, rel) = if let Some(job) = &ws.job {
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

impl HostOps for Local {
    fn lock_clone(&self, clone: &str) -> Result<super::CloneGuard, HostError> {
        // A file beside the clone: across processes (a builder and `build shell`).
        let l = crate::lock::FileLock::lock(Path::new(&format!("{clone}.lock")))
            .map_err(|e| HostError::Failed(format!("locking {clone}: {e}")))?;
        Ok(Box::new(l))
    }

    fn exists(&self, path: &str) -> Result<bool, HostError> {
        Ok(std::fs::symlink_metadata(path).is_ok())
    }
    fn is_dir(&self, path: &str) -> Result<bool, HostError> {
        // A directory itself, not a link (or junction) to one, as
        // `crate::exec::ssh` and `crates/bridge/src/reclaim.rs` read it.
        Ok(
            std::fs::symlink_metadata(path)
                .is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink()),
        )
    }
    fn mkdirs(&self, path: &str) -> Result<(), HostError> {
        std::fs::create_dir_all(path).map_err(|e| HostError::Failed(format!("{path}: {e}")))
    }
    fn worktree_source(&self, source: &str) -> Result<String, HostError> {
        worktree_source(source).map_err(HostError::Failed)
    }
    fn remove(&self, path: &str) -> Result<(), HostError> {
        match std::fs::symlink_metadata(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(HostError::Failed(format!("reading {path}: {e}"))),
            Ok(m) if m.is_dir() => std::fs::remove_dir_all(path)
                .map_err(|e| HostError::Failed(format!("removing {path}: {e}"))),
            Ok(_) => std::fs::remove_file(path)
                .map_err(|e| HostError::Failed(format!("removing {path}: {e}"))),
        }
    }
}

/// Largest bundle a worktree job may name.
const MAX_BUNDLE_BYTES: u64 = 4 << 30;

/// A worktree job's host-local source (hgl-ai#1321), checked before git reads it: no
/// component of the path is a link (a link could lead where the requester did not mean to
/// read), and it is a git directory (itself, or the `.git` of a worktree root) or a
/// `.bundle` file of git's own format. Returns the path git is handed. It reads nothing from
/// the source, and the later fetch writes nothing in it.
pub(crate) fn worktree_source(source: &str) -> Result<String, String> {
    hgl_ai_proto::build::check_worktree_source(source).map_err(|e| e.to_string())?;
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
    hgl_ai_proto::redact::single_line(line.trim(), 384)
}

fn step_diagnostic(tail: &str) -> String {
    format!("Seatbelt builder-step: {}", diagnostic_line(tail))
}

/// User and system time of reaped children so far.
fn children_cpu() -> Duration {
    // SAFETY: `ru` is a valid rusage to write into.
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    if unsafe { libc::getrusage(libc::RUSAGE_CHILDREN, &mut ru) } != 0 {
        return Duration::ZERO;
    }
    let tv = |t: libc::timeval| {
        Duration::from_secs(t.tv_sec.max(0) as u64) + Duration::from_micros(t.tv_usec.max(0) as u64)
    };
    tv(ru.ru_utime) + tv(ru.ru_stime)
}

/// Run `cmd` under `spec` with stdout and stderr into `log`. The shared runner of local
/// steps and of `build shell`'s probes.
pub fn run_capped(cmd: &Command, spec: CapSpec, log: &Path, cancel: &Cancel) -> StepRun {
    let mut r = StepRun {
        cap: Some(spec.mem_bytes),
        ..StepRun::default()
    };
    let file = match std::fs::File::create(log) {
        Ok(f) => f,
        Err(e) => {
            r.error = Some(format!("{}: {e}", log.display()));
            return r;
        }
    };
    let err = match file.try_clone() {
        Ok(f) => f,
        Err(e) => {
            r.error = Some(format!("{}: {e}", log.display()));
            return r;
        }
    };
    run_capped_with(cmd, spec, file.into(), err.into(), cancel, r)
}

/// The most bytes of a fetch's output kept in its log.
const FETCH_LOG_BYTES: u64 = 64 << 20;

/// [`run_capped`] for a child that must not hold the supervisor's log (hgl-ai#559 A5):
/// its stdout and stderr are the write ends of one pipe, and a supervisor thread copies
/// at most [`FETCH_LOG_BYTES`] of it into `log`. The child never has a descriptor of the
/// log file, which it could seek, truncate or keep after the build.
pub fn run_capped_piped(cmd: &Command, spec: CapSpec, log: &Path, cancel: &Cancel) -> StepRun {
    use std::io::{Read as _, Write as _};
    let mut r = StepRun {
        cap: Some(spec.mem_bytes),
        ..StepRun::default()
    };
    let mut file = match std::fs::File::create(log) {
        Ok(f) => f,
        Err(e) => {
            r.error = Some(format!("{}: {e}", log.display()));
            return r;
        }
    };
    // Both ends close on exec: the child gets only the write end, as its stdout and
    // stderr.
    let (mut reader, writer) = match std::io::pipe() {
        Ok(p) => p,
        Err(e) => {
            r.error = Some(format!("a pipe for the fetch's output: {e}"));
            return r;
        }
    };
    let err = match writer.try_clone() {
        Ok(w) => w,
        Err(e) => {
            r.error = Some(format!("a pipe for the fetch's output: {e}"));
            return r;
        }
    };
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = vec![0u8; 64 << 10];
        let mut kept = 0u64;
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let room = FETCH_LOG_BYTES.saturating_sub(kept) as usize;
                    if room > 0 {
                        let _ = file.write_all(&buf[..n.min(room)]);
                        kept += n.min(room) as u64;
                    }
                }
            }
        }
        let _ = done.send(());
    });
    // The CapCommand, and with it this process's copies of the write end, is consumed
    // by the spawn.
    let r = run_capped_with(cmd, spec, writer.into(), err.into(), cancel, r);
    // A descendant that outlives the child may still hold the pipe: the copy is waited
    // for briefly, then left to end on its own.
    let _ = finished.recv_timeout(Duration::from_secs(5));
    r
}

fn run_capped_with(
    cmd: &Command,
    spec: CapSpec,
    stdout: Stdio,
    stderr: Stdio,
    cancel: &Cancel,
    mut r: StepRun,
) -> StepRun {
    let started = Instant::now();
    let before = children_cpu();
    let child = CapCommand::new(spec, cmd)
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr)
        .spawn();
    let child = match child {
        Ok(c) => c,
        Err(e) => {
            r.error = Some(format!("starting the step: {e}"));
            return r;
        }
    };
    let stopper = child.stopper();
    let _hook = cancel.hook(move || stopper.stop());
    match child.wait() {
        Ok(o) => {
            r.exit = Some(o.status);
            r.peak = o.peak_bytes;
            r.stopped = o.stopped;
            r.limit = if o.memory_limit {
                Some("memory")
            } else if o.time_limit {
                Some("time")
            } else {
                None
            };
            if !o.started {
                r.error = Some(o.report(&spec).join("; "));
            }
        }
        Err(e) => r.error = Some(format!("waiting for the step: {e}")),
    }
    r.cpu = Some(children_cpu().saturating_sub(before));
    r.wall = started.elapsed();
    r
}

impl Executor for Local {
    fn kind(&self) -> &'static str {
        "local"
    }

    fn platform(&self) -> Platform {
        self.platform
    }

    fn sdk(&self, name: &str) -> Option<String> {
        self.sdk.get(name).map(|p| {
            hgl_ai_config::expand(p)
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| p.clone())
        })
    }

    fn sdk_names(&self) -> Vec<String> {
        self.sdk.keys().cloned().collect()
    }

    fn has_tool(&self, tool: &str) -> Result<bool, HostError> {
        Ok(find_on_path(tool).is_some())
    }

    fn git(&self, cwd: &str, args: &[&str]) -> Result<Out, HostError> {
        let o = self
            .git
            .output(Path::new(cwd), args)
            .map_err(|e| HostError::Failed(e.to_string()))?;
        Ok(Out {
            ok: o.ok,
            code: o.code,
            stdout: o.stdout,
            stderr: o.stderr,
        })
    }

    fn prepare(&self, c: &Checkout) -> Result<Workspace, Prep> {
        checkout(self, &self.root.display().to_string(), c)
    }

    fn gate_preflight(&self, ws: &Workspace, log: &Path, cancel: &Cancel) -> Option<String> {
        if self.platform != Platform::Macos || !Path::new(&ws.src).join("Cargo.lock").is_file() {
            return None;
        }
        match hgl_ai_seatbelt::needs_profile(self.require_seatbelt) {
            Ok(false) => return None,
            Err(_) => return Some("could not determine the builder profile".into()),
            Ok(true) => {}
        }
        // Fetch for this host using the same Cargo home and profile as the recipe.
        let script = r#"host=$(rustc -vV | sed -n 's/^host: //p')
cargo fetch --offline --locked --target "$host""#;
        let step = StepSpec {
            name: "cargo-preflight".into(),
            cwd: ".".into(),
            cargo: None,
            script: script.into(),
            env: Vec::new(),
            mem_bytes: 1 << 30,
            time: Duration::from_secs(120),
            address_limit: false,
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
        cargo: Option<&CargoPaths>,
        sources: &[crate::recipe::Source],
        log_dir: &Path,
        cancel: &Cancel,
    ) -> Result<Vec<(String, String)>, String> {
        if self.platform == Platform::Macos {
            match self.mac_mode(ws) {
                Ok(MacStepMode::MultiUser) => {
                    return self.profiled_fetch(ws, cargo, sources, log_dir, cancel);
                }
                Ok(_) => {}
                Err(e) => return Err(format!("Seatbelt builder-step: {e}")),
            }
        }
        self.plain_sources(ws, sources, log_dir, cancel)
    }

    fn run_step(&self, ws: &Workspace, step: &StepSpec, log: &Path, cancel: &Cancel) -> StepRun {
        let spec = CapSpec::new(step.mem_bytes)
            .with_time(step.time)
            .with_address_limit(step.address_limit);
        if self.platform != Platform::Macos {
            return run_capped(&direct_step(ws, step), spec, log, cancel);
        }

        self.mac_mode(ws)
            .and_then(|mode| {
                tracing::info!(mode = mode.label(), "macOS local build step");
                match mode {
                    MacStepMode::MultiUser => self.profiled_step(ws, step, log, cancel, spec),
                    MacStepMode::Inherited => {
                        let cmd = inherited_step(
                            step,
                            &Path::new(&ws.src).join(&step.cwd),
                            Path::new(&ws.tmp),
                        )?;
                        Ok(run_capped(&cmd, spec, log, cancel))
                    }
                    MacStepMode::ConsoleUser => {
                        Ok(run_capped(&direct_step(ws, step), spec, log, cancel))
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
        dest: &Path,
        cancel: &Cancel,
    ) -> Vec<PathBuf> {
        let base = Path::new(&ws.src).join(cwd);
        let mut out = Vec::new();
        let mut total = 0u64;
        for p in patterns {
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
            let Ok(directory) = artifact_directory(ws, &dir) else {
                continue;
            };
            let Ok(entries) = rustix::fs::Dir::read_from(&directory) else {
                continue;
            };
            let mut names: Vec<_> = entries
                .flatten()
                .filter_map(|entry| {
                    let name = entry.file_name().to_str().ok()?;
                    (name != "." && name != ".." && wildcard(&pat, name)).then(|| name.to_owned())
                })
                .collect();
            names.sort();
            for n in names {
                if out.len() >= ARTIFACT_FILES || cancel.is_cancelled() {
                    return out;
                }
                use rustix::fs::{Mode, OFlags, openat};
                use std::io::Read as _;
                let Ok(fd) = openat(
                    &directory,
                    n.as_str(),
                    OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                    Mode::empty(),
                ) else {
                    continue;
                };
                let file = std::fs::File::from(fd);
                let Ok(meta) = file.metadata() else { continue };
                let budget = ARTIFACT_LIMIT - total;
                if !meta.is_file() || meta.len() > budget {
                    continue;
                }
                if std::fs::create_dir_all(dest).is_err() {
                    return out;
                }
                // Publish only a complete regular file. Replacing a destination name
                // atomically also avoids following a pre-existing destination symlink.
                let Ok(mut tmp) = tempfile::NamedTempFile::new_in(dest) else {
                    continue;
                };
                let Ok(bytes) = std::io::copy(&mut file.take(budget + 1), &mut tmp) else {
                    continue;
                };
                let to = dest.join(&n);
                use std::os::unix::fs::PermissionsExt;
                let permissions =
                    std::fs::Permissions::from_mode(meta.permissions().mode() & 0o777);
                if bytes <= budget
                    && tmp.as_file().set_permissions(permissions).is_ok()
                    && tmp.persist(&to).is_ok()
                {
                    total += bytes;
                    out.push(to);
                }
            }
        }
        out
    }

    fn cleanup(&self, ws: &Workspace) -> Result<(), HostError> {
        self.source_holds
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(build, _)| *build != ws.build);
        remove_job(self, ws)
    }

    fn clean_all(&self, keep: &std::collections::BTreeSet<String>) -> Result<(), HostError> {
        let jobs = self.root.join("jobs");
        let Ok(rd) = std::fs::read_dir(&jobs) else {
            return Ok(());
        };
        for e in rd.flatten() {
            if keep.contains(&*e.file_name().to_string_lossy()) {
                continue;
            }
            let ws = Workspace {
                src: e.path().join("src").display().to_string(),
                build: String::new(),
                tmp: String::new(),
                job: Some(e.path().display().to_string()),
                clone: None,
                base_sha: None,
                slot: false,
            };
            self.remove(ws.job.as_deref().unwrap_or_default())?;
        }
        // Worktrees of removed job directories.
        if let Ok(rd) = std::fs::read_dir(self.root.join("clones")) {
            for e in rd.flatten() {
                let _ = self.git(&e.path().display().to_string(), &["worktree", "prune"]);
            }
        }
        Ok(())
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
        Ok(hgl_ai_tree::dir_size(Path::new(path)))
    }

    fn remove_cargo_cache(&self, path: &str) -> Result<(), HostError> {
        self.remove(path)
    }

    fn probe(&self, tools: &[String]) -> Result<Probe, HostError> {
        let mut p = Probe {
            free_gb: free_gb(&self.root),
            ..Probe::default()
        };
        for t in tools {
            if let Some(v) = version(t) {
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

pub fn find_on_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

/// The first line of `tool --version`.
fn version(tool: &str) -> Option<String> {
    find_on_path(tool)?;
    let o = Command::new(tool)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .ok()?;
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
    fn confined_steps_drop_credentials_and_preserve_explicit_environment() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let tmp = cwd.join("tmp");
        std::fs::create_dir(&tmp).unwrap();
        let step = StepSpec {
            name: "env".into(),
            cwd: ".".into(),
            env: vec![
                ("RECIPE_VAR".into(), "kept".into()),
                ("TMPDIR".into(), "wrong".into()),
            ],
            script: r#"set -e
test -z "${HGL_AI_HUB_CREDENTIAL+x}"
test -z "${CODEX_HOME+x}"
test "$RECIPE_VAR" = kept
test -n "$HOME"
test "$TMPDIR" = "$PWD/tmp"
touch "$TMPDIR/proof""#
                .into(),
            mem_bytes: 1 << 30,
            time: Duration::from_secs(10),
            address_limit: true,
            cargo: None,
        };
        let mut cmd = inherited_step(&step, &cwd, &tmp).unwrap();
        cmd.env("HGL_AI_HUB_CREDENTIAL", "fixture")
            .env("CODEX_HOME", "fixture");
        assert!(cmd.status().unwrap().success());
        assert!(tmp.join("proof").is_file());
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
                    step_environment(&mut cmd, &step, &launcher_paths).unwrap();
                    cmd.current_dir(&root);
                    cmd
                }
                MacStepMode::Inherited => inherited_step(&step, &root, &root).unwrap(),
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
