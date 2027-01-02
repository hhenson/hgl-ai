use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use hgl_ai_kit::cap;

use crate::cap::{CapSpec, Method};
use crate::container::{self, NONCE_ENV, SLICE_ENV};

use super::memory::{Groups, Sampler};
use super::record::{Container, Dead, Held, Record, Records};
use super::{Cancel, StepRun};

impl Method {
    // Probe the actual cap command once. A user bus socket by itself
    // does not mean the service can start scopes.
    pub fn detect() -> Self {
        #[cfg(all(target_os = "linux", not(test)))]
        {
            static METHOD: std::sync::OnceLock<Method> = std::sync::OnceLock::new();
            *METHOD.get_or_init(|| {
                let program = std::env::var_os("HGL_AI_CAP").unwrap_or_else(|| "cap".into());
                let out = probe(program).output();
                if let Ok(out) = out
                    && out.status.success()
                    && let Ok(CapReply::Result(r)) = cap_output(out.stderr.as_slice(), io::sink())
                    && r.method == Some(cap::Method::Scope)
                    && r.started != Some(false)
                {
                    return Method::Scope;
                }
                Method::Rlimit
            })
        }
        #[cfg(any(not(target_os = "linux"), test))]
        {
            Method::Rlimit
        }
    }
}

/// The cap command that [`Method::detect`] runs. It takes no share of the host's memory:
/// on a full host cap would hold it back or refuse it, and the answer is kept (hgl-ai#5076).
#[cfg(any(target_os = "linux", test))]
fn probe(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let ask = cap::Ask {
        time: Some(Duration::from_secs(10)),
        ..cap::Ask::new(1 << 30)
    };
    let mut cmd = cap::command(program.as_ref(), &ask);
    cmd.args(["--profile", Profile::Build.name(), "--", "/usr/bin/true"])
        .stdin(Stdio::null());
    mark_pooled(&mut cmd, true);
    cmd
}

/// The probe changes only its own namespace and exits before exec. It has
/// no writable executor roots or descendants to record (BUILD-19).
///
/// # Safety
/// The caller must ensure `trial` is safe to run after fork in a multithreaded
/// process. It must use only async-signal-safe operations, without allocation,
/// locking or unwinding.
#[cfg(target_os = "linux")]
pub(super) unsafe fn trial_mounts(
    mut trial: impl FnMut() -> io::Result<i32> + Send + Sync + 'static,
) -> io::Result<std::process::ExitStatus> {
    use std::os::unix::process::CommandExt;

    let mut command = Command::new("/");
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: the caller guarantees the callback is safe here. _exit is
    // async-signal-safe and prevents the child from executing a program.
    unsafe {
        // Return unexpected setup errors through the command errno pipe.
        command.pre_exec(move || libc::_exit(trial()?));
    }
    command.status()
}

/// Tells cap that the pool holds the memory of this step (units/cap, `POOLED_ENV`).
const POOLED_ENV: &str = "HGL_AI_STEP_POOLED";
/// How long a recorded command's leftovers have between TERM and KILL.
const GRACE: Duration = Duration::from_secs(5);

/// The most bytes of a piped child's output kept in its log.
const PIPED_LOG_BYTES: u64 = 64 << 20;
/// More than any pipe holds.
const PIPE_BYTES: usize = 1 << 20;

/// Copy the output of a child to its log, at most `most` bytes, until the pipe closes or
/// the child has ended (`finish`) and the pipe is empty. A descendant that keeps the pipe
/// open, or floods it, holds up nothing: what the child wrote fits in the pipe.
fn copy_output(
    reader: &mut impl io::Read,
    log: &mut impl io::Write,
    most: u64,
    finish: &std::sync::atomic::AtomicBool,
) -> io::Result<()> {
    let mut buf = vec![0u8; 64 << 10];
    let mut kept = 0u64;
    let mut late = 0;
    let mut written = Ok(());
    loop {
        // Before the read: a pipe that was empty while the child ran can hold its last
        // output by now.
        let ended = finish.load(std::sync::atomic::Ordering::Acquire);
        if ended && late >= PIPE_BYTES {
            return written;
        }
        match reader.read(&mut buf) {
            Ok(0) => return written,
            Ok(n) => {
                if ended {
                    late += buf.len();
                }
                let room = most.saturating_sub(kept).min(n as u64);
                if room > 0 && written.is_ok() {
                    written = log.write_all(&buf[..room as usize]);
                    kept += room;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                if ended {
                    return written;
                }
                std::thread::park_timeout(Duration::from_millis(10));
            }
            Err(e) => {
                let why = format!("reading the output: {e}");
                return written.and(Err(io::Error::new(e.kind(), why)));
            }
        }
    }
}

/// A thread that copies a child's output to its log with [`copy_output`].
struct Copier {
    finish: Arc<std::sync::atomic::AtomicBool>,
    thread: std::thread::JoinHandle<io::Result<()>>,
}

impl Copier {
    /// `reader` does not block.
    fn start(
        mut reader: impl io::Read + Send + 'static,
        mut log: Box<dyn io::Write + Send>,
        most: u64,
    ) -> Copier {
        let finish = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ended = finish.clone();
        let thread = std::thread::spawn(move || {
            copy_output(&mut reader, &mut log, most, &ended)?;
            log.flush()
        });
        Copier { finish, thread }
    }

    /// The child has ended: copy what is left.
    fn end(self) -> io::Result<()> {
        self.finish
            .store(true, std::sync::atomic::Ordering::Release);
        self.thread.thread().unpark();
        self.thread
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("the copy of the output panicked")))
    }
}

/// A new named pipe at `path`: its read end, which does not block, and a write end. While
/// that one is held, the reader sees no end before the child has opened the pipe.
fn named_pipe(path: &Path) -> io::Result<(std::fs::File, std::fs::File)> {
    use std::os::unix::{ffi::OsStrExt as _, fs::OpenOptionsExt as _};
    let name = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: a NUL-terminated path; mkfifo reads it only.
    if unsafe { libc::mkfifo(name.as_ptr(), 0o600) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let mut read = std::fs::File::options();
    read.read(true).custom_flags(libc::O_NONBLOCK);
    Ok((
        read.open(path)?,
        std::fs::File::options().write(true).open(path)?,
    ))
}

/// A captured command's memory: Git's, with no time limit (as before it was recorded).
const CAPTURE_MEM: u64 = 8 << 30;
const CAPTURE_TIME: Duration = Duration::from_secs(1800);

/// Starts a lane's children; see the module documentation.
#[derive(Clone, Default)]
pub struct Launcher {
    recorder: Option<Arc<Recorder>>,
    waits: crate::waits::Live,
    /// The builder's host, for the command that an error names.
    host: Option<String>,
    /// The records of the builder beside this process, which records nothing itself.
    observed: Option<Records>,
}

struct Recorder {
    records: Records,
    method: Method,
    /// Where the cgroups are; `None` on macOS. There no other process's environment can
    /// be read either, so the nonce finds nothing.
    cgroups: Option<PathBuf>,
    /// The slice of this start's commands, where cap runs them in scopes.
    slice: Option<String>,
    /// Former holders' records whose command is not proven gone. Their locks stay held.
    kept: std::sync::Mutex<Vec<Arc<Dead>>>,
    /// Held while one of them is judged and removed: a second caller would find its
    /// files gone, and take that for no proof.
    settling: std::sync::Mutex<()>,
    /// Changes when a record is kept, or no longer.
    changes: tokio::sync::watch::Sender<()>,
    stop_slices: StopSlices,
}

/// Has the user manager stop these slices.
type StopSlices = Box<dyn Fn(&[String]) + Send + Sync>;

fn stop_slices(names: &[String]) {
    let stopped = Command::new("systemctl")
        .args(["--user", "--no-block", "stop"])
        .args(names)
        .env("XDG_RUNTIME_DIR", runtime_dir())
        .stdin(Stdio::null())
        .output();
    if !stopped.as_ref().is_ok_and(|out| out.status.success()) {
        tracing::warn!(?stopped, "cannot drop the slices of former starts");
    }
    let weighted = weighted(&settings_dir(), names);
    if weighted.is_empty() {
        return;
    }
    let reverted = Command::new("systemctl")
        .args(["--user", "revert"])
        .args(weighted)
        .env("XDG_RUNTIME_DIR", runtime_dir())
        .stdin(Stdio::null())
        .output();
    if !reverted.as_ref().is_ok_and(|out| out.status.success()) {
        tracing::warn!(?reverted, "cannot drop the CPU weights of former starts");
    }
}

/// Where the user manager keeps what `set-property --runtime` sets. It outlasts the slice,
/// and is there before it.
fn settings_dir() -> PathBuf {
    runtime_dir().join("systemd/user.control")
}

/// The slices that have settings in `dir`.
fn with_settings(dir: &Path) -> impl Iterator<Item = String> {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    entries.filter_map(|entry| {
        let name = entry.file_name();
        let name = name.to_str()?.strip_suffix(".d")?;
        container::valid_slice(name).then(|| name.to_owned())
    })
}

/// Those of `slices`, and of the slices in them, that have settings in `dir`.
fn weighted(dir: &Path, slices: &[String]) -> Vec<String> {
    let ours = |name: &String| {
        slices.iter().any(|slice| {
            let stem = slice.strip_suffix(".slice").unwrap_or(slice);
            let rest = name.strip_prefix(stem);
            rest.is_some_and(|rest| rest == ".slice" || rest.starts_with('-'))
        })
    };
    with_settings(dir).filter(ours).collect()
}

/// The slices of starts, named `prefix...`, that have no process: those below `root`, and
/// those that only have settings in `dir`, as their start ended before its first scope.
fn former_slices(root: &Path, dir: &Path, prefix: &str) -> Vec<String> {
    let mut names = container::empty_slices(root, prefix).unwrap_or_default();
    let start = |name: String| {
        let rest = name.strip_prefix(prefix)?.strip_suffix(".slice")?;
        // A dash begins the name of a slice in it.
        let id = rest.split('-').next()?;
        Some(format!("{prefix}{id}.slice"))
    };
    let set: std::collections::BTreeSet<_> = with_settings(dir).filter_map(start).collect();
    for name in set {
        if !names.contains(&name) && container::slice_is_empty(root, &name).unwrap_or(false) {
            names.push(name);
        }
    }
    names
}

/// Give `slice` this CPU weight, whether it runs already or not. Whether that worked.
pub(crate) fn set_cpu_weight(slice: &str, weight: u32) -> bool {
    let set = Command::new("systemctl")
        .args(["--user", "--runtime", "set-property", slice])
        .arg(format!("CPUWeight={weight}"))
        .env("XDG_RUNTIME_DIR", runtime_dir())
        .stdin(Stdio::null())
        .output();
    let worked = set.as_ref().is_ok_and(|out| out.status.success());
    if !worked {
        tracing::warn!(slice, weight, ?set, "cannot set a CPU weight");
    }
    worked
}

/// The profiles that this unit asks cap for. A launch takes only one of these, so the
/// test that asks cap for each of them misses none (hgl-ai#3006).
macro_rules! profiles {
    ($($profile:ident = $name:literal),+) => {
        #[derive(Clone, Copy)]
        enum Profile {
            $($profile),+
        }

        impl Profile {
            #[cfg(all(test, feature = "integration", target_os = "linux"))]
            const ALL: &[Profile] = &[$(Profile::$profile),+];

            fn name(self) -> &'static str {
                match self {
                    $(Profile::$profile => $name),+
                }
            }
        }
    };
}
profiles!(Build = "build", Fetch = "fetch", Source = "source");

/// One command about to start, recorded or not.
pub struct Launch {
    #[cfg(target_os = "linux")]
    pub(super) mounts: Option<super::mounts::Mounts>,
    recorded: Option<(Held, Arc<Recorder>)>,
    /// The gate was opened, so cap may have started the command.
    released: bool,
    roots: Vec<PathBuf>,
    readable: Vec<PathBuf>,
    #[cfg(target_os = "linux")]
    offline: bool,
    profile: Profile,
    // Where Git's configuration is read from, if not the command's directory.
    config_dir: Option<PathBuf>,
    /// The shell command that feeds the captured one, and its lines.
    input: Option<(String, String)>,
    diagnostics: Option<PathBuf>,
    // Keep cap's scratch alive through the final sweep.
    temp: Option<PathBuf>,
    unrecorded_temp: Option<tempfile::TempDir>,
    registration: Option<crate::driver::SliceRegistration>,
    /// The slice of its build, inside the one that the record names.
    build_slice: Option<String>,
    /// Where the launcher has its cgroups and its records.
    places: Option<(PathBuf, PathBuf)>,
}
/// What a takeover found in the records of former holders.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Survey {
    /// Records whose owner is gone.
    pub dead: usize,
    /// Processes signalled.
    pub killed: usize,
    /// Records whose containers are proven empty now.
    pub proven: usize,
    /// The roots of the records not proven empty: `None` where a record could not be
    /// read, whose roots are unknown.
    pub unproven: Vec<Option<Vec<String>>>,
    /// Records live processes hold (an outgoing builder's, hgl-ai#1122).
    pub live: usize,
}

impl Launcher {
    pub fn unrecorded() -> Launcher {
        Launcher::default()
    }

    /// Record each command in `dir`, its container a slice where `method` is
    /// [`Method::Scope`], else a session.
    pub fn recorded(dir: PathBuf, method: Method) -> Launcher {
        let own = new_nonce().ok().filter(|_| method == Method::Scope);
        let slice = own.and_then(|id| own_slice(&dir, outer_slice().as_deref(), &id));
        Launcher {
            recorder: Some(Arc::new(Recorder {
                records: Records::new(dir),
                method,
                cgroups: cfg!(not(target_os = "macos")).then(|| container::CGROUPS.into()),
                slice,
                kept: Default::default(),
                settling: Default::default(),
                changes: Default::default(),
                stop_slices: Box::new(stop_slices),
            })),
            ..Launcher::default()
        }
    }

    /// Look for cgroups in `cgroups`, and have `stop` stop slices. Gives the name of a slice
    /// of a former start too.
    #[cfg(test)]
    pub(crate) fn with_slices(mut self, cgroups: PathBuf, stop: StopSlices) -> (Self, String) {
        let recorder = self.recorder.as_mut().and_then(Arc::get_mut);
        let recorder = recorder.expect("a new launcher");
        recorder.cgroups = Some(cgroups);
        recorder.stop_slices = stop;
        let prefix = slice_prefix(recorder.records.dir(), outer_slice().as_deref());
        (self, format!("{prefix}former.slice"))
    }

    /// For a process beside the builder that records in `dir` (`build shell`): it records
    /// nothing, and takes no checkout where a recorded command may still write.
    pub fn observing(dir: PathBuf) -> Launcher {
        Launcher {
            observed: Some(Records::new(dir)),
            ..Launcher::default()
        }
    }

    /// An error if one of the observed commands that `pick` takes may still run. One of a
    /// build that runs now counts too: nothing tells it from one that is kept.
    fn observe(&self, pick: impl Fn(&Dead) -> bool) -> io::Result<()> {
        let Some(records) = &self.observed else {
            return Ok(());
        };
        let cgroups = cfg!(not(target_os = "macos")).then(|| Path::new(container::CGROUPS));
        for dead in records.seen()? {
            if pick(&dead)
                && !dead.past()
                && !dead.roots_gone()
                && !dead.finished(cgroups).unwrap_or(false)
            {
                return Err(io::Error::other(format!(
                    "a command of the builder may still write there. Try again once it has \
                     ended. If the builder keeps its record, first make sure that it is gone, \
                     then `{SETTLE}{} --host {} --reason TEXT` (record {})",
                    dead.nonce(),
                    self.host(),
                    dead.path().display()
                )));
            }
        }
        Ok(())
    }

    pub(crate) fn with_waits(mut self, waits: crate::waits::Live) -> Launcher {
        self.waits = waits;
        self
    }

    pub(crate) fn on_host(mut self, host: Option<String>) -> Launcher {
        self.host = host;
        self
    }

    /// A launcher that looks for its cgroups there, or has none, as on macOS.
    #[cfg(test)]
    pub(crate) fn with_cgroups(dir: PathBuf, cgroups: Option<PathBuf>) -> Launcher {
        let mut launcher = Self::recorded(dir, Method::Rlimit);
        let recorder = launcher.recorder.as_mut().and_then(Arc::get_mut);
        recorder.expect("a new launcher").cgroups = cgroups;
        launcher
    }

    pub fn records(&self) -> Option<&Records> {
        self.recorder.as_ref().map(|r| &r.records)
    }

    /// Whether this launcher's containers prove themselves empty (cgroups); `None` when
    /// it records nothing.
    pub fn proves_empty(&self) -> Option<bool> {
        self.recorder.as_ref().map(|r| r.method == Method::Scope)
    }

    /// Record a command that is about to start: `what` it is and everything it may write.
    /// `readable` is what else it may read: cap refuses one inside a writable root, and
    /// for a fetch any overlap of the two.
    pub fn start(&self, what: &str, roots: &[&Path], readable: &[&Path]) -> io::Result<Launch> {
        let recorded = if let Some(r) = &self.recorder {
            let held = r.records.create(Record {
                nonce: new_nonce()?,
                what: what.into(),
                owner: std::process::id(),
                container: Container::Session {
                    sid: None,
                    leader: None,
                },
                roots: roots.iter().map(|p| p.display().to_string()).collect(),
                boot: crate::procs::boot_id(),
                slice: r.slice.clone(),
            })?;
            Some((held, r.clone()))
        } else {
            None
        };
        Ok(Launch {
            #[cfg(target_os = "linux")]
            mounts: None,
            recorded,
            released: false,
            roots: roots.iter().map(|p| p.to_path_buf()).collect(),
            readable: readable.iter().map(|p| p.to_path_buf()).collect(),
            config_dir: None,
            input: None,
            diagnostics: None,
            temp: None,
            unrecorded_temp: None,
            registration: None,
            build_slice: None,
            places: self.recorder.as_ref().and_then(|r| {
                let cgroups = r.cgroups.clone()?;
                Some((cgroups, r.records.dir().to_owned()))
            }),
            #[cfg(target_os = "linux")]
            offline: what == "resource",
            profile: match what {
                #[cfg(not(target_os = "linux"))]
                "resource" => Profile::Source,
                "fetch" | "toolchain" => Profile::Fetch,
                "source" => Profile::Source,
                _ => Profile::Build,
            },
        })
    }
    /// Take over the commands of former holders, before anything is cleaned: end what can
    /// be found of each, then remove the records of those proven gone ([`Dead::past`],
    /// [`Dead::finished`]). Any other is kept: [`Launcher::settle`] answers for its roots.
    /// Records live processes hold are left alone.
    pub fn take_over(&self) -> io::Result<Survey> {
        let Some(r) = &self.recorder else {
            return Ok(Survey::default());
        };
        self.end_dead(r)
    }

    /// End the commands that the process `owner` left, which ran beside this one and is gone.
    /// Gives the roots of all that other processes left and that are not proven gone, as
    /// [`Survey::unproven`] has them: this look can be the first to find those of another one.
    pub fn end_left(&self, owner: u32) -> io::Result<Vec<Option<Vec<String>>>> {
        let Some(r) = &self.recorder else {
            return Ok(Vec::new());
        };
        let known = r.kept().iter().map(|d| d.nonce().to_owned()).collect();
        r.records.let_go(owner, &known)?;
        self.end_dead(r)?;
        // One of this process fences its roots itself.
        let own = std::process::id();
        let kept = r.kept();
        let records = kept.iter().map(|dead| dead.record.as_ref());
        Ok(records
            .filter(|record| record.is_none_or(|r| r.owner == owner || r.owner != own))
            .map(|record| record.map(|record| record.roots.clone()))
            .collect())
    }

    fn end_dead(&self, r: &Recorder) -> io::Result<Survey> {
        let grace = self.waits.get().cap_grace;
        let mut s = Survey::default();
        // All are kept from the start, so a failure here leaves none out.
        let found = {
            let dead = r.records.dead()?;
            let mut kept = r.kept();
            kept.extend(dead.into_iter().map(Arc::new));
            kept.clone()
        };
        r.changes.send_replace(());
        // Nothing gets a signal for a record of an earlier start of the host.
        let running: Vec<_> = found.iter().filter(|dead| !dead.past()).collect();
        // Each cap gets its TERM first, so that they end their commands side by side. Each
        // one's grace counts from its own TERM.
        let mut stopping = Vec::new();
        for dead in &running {
            let session = dead.session();
            let end = session
                .as_ref()
                .is_some_and(container::stop_leader)
                .then(|| Instant::now() + grace);
            stopping.push((session, end));
        }
        for (dead, (session, end)) in running.into_iter().zip(stopping) {
            #[cfg(target_os = "macos")]
            if let Some(Record {
                container: Container::Profile { sid, leader, .. },
                ..
            }) = &dead.record
            {
                let tree = dead.profile_tree()?;
                s.killed += tree.recover(Some((*sid, *leader)))?;
                s.proven += 1;
                r.remove(dead)?;
                continue;
            }
            if let Some(session) = &session {
                if let Some(end) = end {
                    s.killed += 1;
                    container::await_leader(session, end);
                }
                s.killed += container::empty_session(session, GRACE);
            }
            // cap runs its command in another session. Where cap did not end it, only the
            // nonce finds it.
            if r.cgroups.is_some() {
                s.killed += container::kill_carriers(dead.nonce());
            }
        }
        // They share the slice of their start, so it is empty only after all have ended.
        for dead in &found {
            s.dead += 1;
            // Its profile has shown it empty above.
            #[cfg(target_os = "macos")]
            if !dead.past()
                && dead
                    .record
                    .as_ref()
                    .is_some_and(|r| r.container.is_profile())
            {
                continue;
            }
            s.unproven
                .push(dead.record.as_ref().map(|r| r.roots.clone()));
            r.settled(dead)?;
        }
        // The kept ones are locked by this process.
        s.live = r.records.live()?.saturating_sub(r.kept().len());
        Ok(s)
    }

    /// Have the user manager forget the slices of former starts. Only where no other builder
    /// runs here: the slice of one is empty between two commands.
    pub fn drop_slices(&self) {
        if let Some(r) = &self.recorder {
            r.drop_slices();
        }
    }

    /// Its `changed` returns when a command is kept as not proven gone, or no longer.
    pub fn kept_changes(&self) -> Option<tokio::sync::watch::Receiver<()>> {
        self.recorder.as_ref().map(|r| r.changes.subscribe())
    }

    /// Whether some former holder's command is not proven gone.
    pub fn unsettled(&self) -> bool {
        self.recorder.as_ref().is_some_and(|r| !r.kept().is_empty())
            || self.observe(|_| true).is_err()
    }

    /// Whether no former holder's command may still write in `dir` (anywhere, for
    /// `None`). What the nonce finds of one is killed again; the error names the record.
    pub fn settle(&self, dir: Option<&str>) -> io::Result<()> {
        let Some(r) = &self.recorder else {
            return self.observe(|dead| dead.touches(dir));
        };
        r.settle(self.host(), |dead| dead.touches(dir))
    }

    /// The same for every command that may write outside each of `others`.
    pub fn settle_outside(&self, others: &[String]) -> io::Result<()> {
        let Some(r) = &self.recorder else {
            return self.observe(|dead| dead.leaves(others));
        };
        r.settle(self.host(), |dead| dead.leaves(others))
    }

    /// The same for a new checkout `key` (or any new checkout of the host, for `None`):
    /// a record whose roots stay inside another tree place does not hold `key`.
    pub fn settle_outside_for(&self, others: &[String], key: Option<&str>) -> io::Result<()> {
        let Some(r) = &self.recorder else {
            return self.observe(|dead| dead.leaves_for(others, key));
        };
        r.settle(self.host(), |dead| dead.leaves_for(others, key))
    }

    /// Whether the record `nonce` is currently kept (non-blocking in-memory check).
    pub fn has_kept(&self, nonce: &str) -> bool {
        self.recorder
            .as_ref()
            .is_some_and(|r| r.kept().iter().any(|d| d.nonce() == nonce))
    }

    fn host(&self) -> &str {
        self.host.as_deref().unwrap_or("HOST")
    }

    fn kept(&self, nonce: &str) -> Option<(&Recorder, Arc<Dead>)> {
        let r = self.recorder.as_deref()?;
        let dead = r.kept().iter().find(|d| d.nonce() == nonce).cloned();
        dead.map(|dead| (r, dead))
    }

    /// Whether the record `nonce` is kept, for want of a proof that its command has ended.
    /// An error: a process still carries the nonce, so the command has not.
    pub fn keeps(&self, nonce: &str) -> io::Result<bool> {
        let Some((_, dead)) = self.kept(nonce) else {
            return Ok(false);
        };
        if !dead.past()
            && let Some(process) = container::nonce_carriers(nonce).first()
        {
            return Err(io::Error::other(format!(
                "process {} still runs, and it is of the command of record {nonce}: end it first",
                process.pid()
            )));
        }
        Ok(true)
    }

    /// Set aside the missing proof for the record `nonce`, so that it holds no checkout any
    /// more. That no process carries the nonce is no proof ([`container::nonce_carriers`]):
    /// the operator has made sure that the command is gone.
    pub fn set_aside(&self, nonce: &str) -> io::Result<()> {
        if self.keeps(nonce)?
            && let Some((r, dead)) = self.kept(nonce)
        {
            let _one = r.settling();
            r.remove(&dead)?;
            tracing::warn!(record = %dead.path().display(), "set aside by an override");
        }
        Ok(())
    }
}

/// How the command begins that sets aside the missing proof of a record.
pub(crate) const SETTLE: &str = "hgl-ai build override settle ";

/// If `reason` says that a kept command record refused a checkout, return its
/// `(nonce, command, record_path)`. Requires closing delimiters so truncated strings
/// never produce a half-command or half-path.
pub(crate) fn refused_record(reason: &str) -> Option<(String, String, Option<String>)> {
    let mut rest = reason;
    let command = loop {
        let (_, after_open) = rest.split_once('`')?;
        let (inside, after_close) = after_open.split_once('`')?;
        if inside.starts_with(SETTLE) {
            break inside.to_owned();
        }
        rest = after_close;
    };
    let nonce = command
        .strip_prefix(SETTLE)?
        .split_whitespace()
        .next()
        .filter(|n| crate::container::valid_nonce(n))?
        .to_owned();
    let path = reason.split_once("(record ").and_then(|(_, rest)| {
        let end = rest.find([';', ')'])?;
        let p = rest[..end].trim();
        (!p.is_empty()).then(|| p.to_owned())
    });
    Some((nonce, command, path))
}

impl Recorder {
    fn settle(&self, host: &str, pick: impl Fn(&Dead) -> bool) -> io::Result<()> {
        let r = self;
        // They stay listed meanwhile: a second caller must not read an empty list.
        let mut found = r.kept().clone();
        found.retain(|dead| pick(dead));
        let mut unproven = None;
        let mut failed = None;
        for dead in &found {
            if r.cgroups.is_some() && !dead.past() {
                container::kill_carriers(dead.nonce());
            }
            match r.settled(dead) {
                Ok(true) => {}
                Ok(false) => {
                    unproven.get_or_insert(dead);
                }
                Err(error) => {
                    failed.get_or_insert(error);
                }
            }
        }
        if let Some(error) = failed {
            return Err(error);
        }
        match unproven {
            None => Ok(()),
            // The command comes first: a build's `reason` is cut at 240 bytes.
            Some(dead) => Err(io::Error::other(format!(
                "a former command may still write there. First make sure that it is gone, then \
                 `{SETTLE}{} --host {host} --reason TEXT` (record {}; a restart of the host \
                 clears it too)",
                dead.nonce(),
                dead.path().display()
            ))),
        }
    }

    fn kept(&self) -> std::sync::MutexGuard<'_, Vec<Arc<Dead>>> {
        self.kept.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn settling(&self) -> std::sync::MutexGuard<'_, ()> {
        self.settling.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Remove the record of a command proven gone, or keep it. Whether it is gone. A
    /// process that has the nonce outweighs the proof.
    fn settled(&self, dead: &Dead) -> io::Result<bool> {
        let _one = self.settling();
        // Another caller has settled it since this one listed it.
        if !self.kept().iter().any(|k| k.nonce() == dead.nonce()) {
            return Ok(true);
        }
        let past = dead.past();
        let roots_gone = !past && dead.roots_gone();
        let proof = if past || roots_gone {
            Ok(true)
        } else {
            dead.finished(self.cgroups.as_deref())
        };
        let gone = past
            || roots_gone
            || matches!(proof, Ok(true))
                && (self.cgroups.is_none() || container::nonce_carriers(dead.nonce()).is_empty());
        if gone {
            self.remove(dead)?;
            if roots_gone {
                tracing::info!(
                    record = %dead.path().display(),
                    "settled a former command whose roots are all gone"
                );
            }
        } else {
            let mut previous = dead.last_warning.lock().unwrap_or_else(|e| e.into_inner());
            let outcome = proof.map(|_| ()).map_err(|error| error.to_string());
            if previous.as_ref() != Some(&outcome) {
                tracing::warn!(
                    record = %dead.path().display(),
                    error = ?outcome.as_ref().err(),
                    "a command whose cap is gone may still run"
                );
                *previous = Some(outcome);
            }
        }
        Ok(gone)
    }

    /// Have the user manager forget the slices of former starts that are empty. Each start
    /// has its own, and an empty one stays until it is stopped.
    fn drop_slices(&self) {
        let (Some(root), Some(own)) = (&self.cgroups, &self.slice) else {
            return;
        };
        let prefix = slice_prefix(self.records.dir(), outer_slice().as_deref());
        let mut names = former_slices(root, &settings_dir(), &prefix);
        names.retain(|name| name != own);
        if !names.is_empty() {
            (self.stop_slices)(&names);
        }
    }

    /// The cap of `held` is gone. Unless its command has `ended` too, the record is one of
    /// a former holder: without the proof that those need, it fences its roots, now and
    /// after a restart.
    fn release(&self, held: Held, ended: bool) {
        if ended && held.try_remove().is_ok() {
            return;
        }
        let dead = Arc::new(held.into_dead());
        self.kept().push(dead.clone());
        self.changes.send_replace(());
        if let Err(error) = self.settled(&dead) {
            tracing::warn!(%error, "cannot remove the record of an ended command");
        }
    }

    /// It stays kept if its files cannot be removed.
    fn remove(&self, dead: &Dead) -> io::Result<()> {
        dead.remove()?;
        self.kept().retain(|k| k.nonce() != dead.nonce());
        self.changes.send_replace(());
        Ok(())
    }
}

/// Where the user manager's socket is, found as cap does.
fn runtime_dir() -> PathBuf {
    match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(dir) if !dir.is_empty() => dir.into(),
        // SAFETY: getuid has no preconditions.
        _ => format!("/run/user/{}", unsafe { libc::getuid() }).into(),
    }
}

/// The slice that this process has its limits from: an agent's turn, where it is in one.
fn outer_slice() -> Option<String> {
    std::env::var(SLICE_ENV).ok()
}

/// How the slices of the starts that record in `dir` begin. They are inside `outer`, so
/// its limits hold for them too: systemd puts `a-b.slice` in `a.slice`.
fn slice_prefix(dir: &Path, outer: Option<&str>) -> String {
    use sha2::{Digest as _, Sha256};
    let tag = hex::encode(&Sha256::digest(dir.as_os_str().as_encoded_bytes())[..8]);
    let outer = outer
        .and_then(|name| name.strip_suffix(".slice"))
        .filter(|name| !name.is_empty())
        .unwrap_or("app");
    format!("{outer}-hgl_ai_builder_{tag}_")
}

/// The slice of the start `id`. `None` where cap would not take the name, as inside one
/// that is long already: cap would use another slice, and this one would look empty.
fn own_slice(dir: &Path, outer: Option<&str>, id: &str) -> Option<String> {
    Some(format!("{}{id}.slice", slice_prefix(dir, outer)))
        .filter(|name| container::valid_slice(name))
}

pub(crate) fn new_nonce() -> io::Result<String> {
    use std::io::Read as _;
    let mut bytes = [0u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(hex::encode(bytes))
}

/// `cmd`'s program, arguments, environment changes and working directory, in a new
/// command.
fn copy(cmd: &Command) -> Command {
    let mut c = Command::new(cmd.get_program());
    c.args(cmd.get_args());
    placed_as(c, cmd)
}

/// `c` with the environment and the directory of `cmd`.
fn placed_as(mut c: Command, cmd: &Command) -> Command {
    for (k, v) in cmd.get_envs() {
        match v {
            Some(v) => c.env(k, v),
            None => c.env_remove(k),
        };
    }
    if let Some(d) = cmd.get_current_dir() {
        c.current_dir(d);
    }
    c
}

/// `cmd` with these lines ([`super::Lines`]), where a captured command has the gate's word
/// on its standard input. The shell ends with its exit.
fn feed(cmd: &Command, (script, lines): &(String, String)) -> Command {
    let mut c = Command::new("/bin/sh");
    c.args(["-c", script, "sh", lines])
        .arg(cmd.get_program())
        .args(cmd.get_args());
    placed_as(c, cmd)
}

/// Read one byte past the limit to distinguish an exact fit from a truncated answer.
fn small_output(reader: impl io::Read, limit: u64) -> io::Result<String> {
    use io::Read as _;
    let mut text = String::new();
    reader
        .take(limit.saturating_add(1))
        .read_to_string(&mut text)?;
    if text.len() as u64 > limit {
        return Err(io::Error::other("Git output exceeded the byte limit"));
    }
    Ok(text)
}

/// Write the system's and the account's Git configuration, with its includes, to
/// `path` for one command. Only a command that uses the network gets all of it: it can
/// hold credentials (`http.<url>.extraHeader`, a rewritten URL). Any other gets
/// `safe.*` alone. A credential helper or key file that needs the home stays out of
/// reach.
fn write_git_config(
    cmd: &Command,
    dir: Option<&Path>,
    path: &Path,
    network: bool,
) -> io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut query = Command::new(cmd.get_program());
    for (k, v) in cmd.get_envs() {
        match v {
            Some(v) => query.env(k, v),
            None => query.env_remove(k),
        };
    }
    // An includeIf can depend on the repository or its branch, so read from `dir`. The
    // repository's own settings have another scope, and git_config leaves them out.
    if let Some(dir) = dir {
        query.current_dir(dir);
    }
    let out = query
        .args(["config", "--includes", "--show-scope", "--null", "--list"])
        .stdin(Stdio::null())
        .output()?;
    if !out.status.success() {
        return Err(io::Error::other("cannot read the Git configuration"));
    }
    let text = git_config(&out.stdout, network)
        .ok_or_else(|| io::Error::other("unexpected Git configuration list"))?;
    std::fs::File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?
        .write_all(&text)
}

/// A configuration file with the entries of `git config --show-scope --null --list`.
fn git_config(list: &[u8], network: bool) -> Option<Vec<u8>> {
    let quote = |text: &[u8], out: &mut Vec<u8>| {
        out.push(b'"');
        for &b in text {
            match b {
                b'\n' => out.extend(b"\\n"),
                b'"' | b'\\' => out.extend([b'\\', b]),
                _ => out.push(b),
            }
        }
        out.push(b'"');
    };
    let mut out = Vec::new();
    let Some(list) = list.strip_suffix(b"\0") else {
        return list.is_empty().then_some(out);
    };
    let mut fields = list.split(|b| *b == 0);
    while let Some(scope) = fields.next() {
        let entry = fields.next()?;
        // The command scope is this process's environment, which the child has too.
        if !matches!(scope, b"system" | b"global") {
            continue;
        }
        let split = entry.iter().position(|b| *b == b'\n');
        let (key, value) = match split {
            Some(at) => (&entry[..at], Some(&entry[at + 1..])),
            None => (entry, None),
        };
        let first = key.iter().position(|b| *b == b'.')?;
        let last = key.iter().rposition(|b| *b == b'.')?;
        let section = &key[..first];
        // An include's entries are in the list already.
        if matches!(section, b"include" | b"includeif") || (!network && section != b"safe") {
            continue;
        }
        out.push(b'[');
        out.extend(section);
        if first < last {
            out.push(b' ');
            quote(&key[first + 1..last], &mut out);
        }
        out.extend(b"]\n\t");
        out.extend(&key[last + 1..]);
        if let Some(value) = value {
            out.extend(b" = ");
            quote(value, &mut out);
        }
        out.push(b'\n');
    }
    Some(out)
}

impl Launch {
    pub(super) fn step_temp(&mut self, scratch: &Path) -> io::Result<()> {
        use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};

        let scratch = scratch.canonicalize()?;
        let path = if let Some((held, _)) = &mut self.recorded {
            let path = scratch.join(super::record::runner_name(&held.record().nonce));
            held.add_runner(&path)?;
            std::fs::DirBuilder::new().mode(0o700).create(&path)?;
            path
        } else {
            let temp = tempfile::Builder::new()
                .prefix(".step-runner-")
                .permissions(std::fs::Permissions::from_mode(0o700))
                .tempdir_in(scratch)?;
            let path = temp.path().to_owned();
            self.unrecorded_temp = Some(temp);
            path
        };
        self.temp = Some(path);
        Ok(())
    }

    pub fn nonce(&self) -> Option<&str> {
        self.recorded
            .as_ref()
            .map(|(h, _)| h.record().nonce.as_str())
    }

    /// The pool has admitted it. In a scope it then runs in the slice of its build. The
    /// record keeps the slice of this start, which is empty only when that one is.
    pub(super) fn admitted(&mut self, registration: Option<crate::driver::SliceRegistration>) {
        self.build_slice = registration
            .as_ref()
            .zip(self.slice())
            .and_then(|(step, start)| step.slice_in(start));
        self.registration = registration;
    }

    fn slice(&self) -> Option<&str> {
        if let Some(slice) = &self.build_slice {
            return Some(slice);
        }
        self.recorded.as_ref()?.0.record().slice.as_deref()
    }

    /// Samples a step of the pool, where it has cgroups.
    fn sampler(&self) -> Option<Sampler> {
        self.registration.as_ref()?;
        let (root, records) = self.places.clone()?;
        let groups = Groups::new(root, self.slice()?, self.nonce()?, records);
        Sampler::start(groups)
    }

    /// `cmd` carrying the nonce, and the slice for a cap: in its environment, and as the first assignment of an
    /// `env -i` command, whose own environment does not reach what it starts. A wrapper
    /// that does not carry the environment (a Seatbelt launch) wraps the tagged command.
    pub fn tag(&self, cmd: &Command) -> Command {
        let Some(nonce) = self.nonce() else {
            return copy(cmd);
        };
        let env_i = Path::new(cmd.get_program()).file_name() == Some("env".as_ref())
            && cmd.get_args().next() == Some("-i".as_ref());
        let mut c = if env_i {
            let mut c = Command::new(cmd.get_program());
            c.arg("-i")
                .arg(format!("{NONCE_ENV}={nonce}"))
                .args(self.slice().map(|slice| format!("{SLICE_ENV}={slice}")))
                .args(cmd.get_args().skip(1));
            for (k, v) in cmd.get_envs() {
                match v {
                    Some(v) => c.env(k, v),
                    None => c.env_remove(k),
                };
            }
            if let Some(d) = cmd.get_current_dir() {
                c.current_dir(d);
            }
            c
        } else {
            copy(cmd)
        };
        c.env(NONCE_ENV, nonce);
        if let Some(slice) = self.slice() {
            c.env(SLICE_ENV, slice);
        }
        c
    }

    /// Run `cmd` under `spec` with stdout and stderr into `log`.
    pub fn run(self, cmd: &Command, spec: CapSpec, log: &Path, cancel: &Cancel) -> StepRun {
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
        self.capped(cmd, spec, file.into(), Box::new(err), cancel, r)
    }

    /// [`Launch::run`] for a step of a macOS profile (hgl-ai#4609): a program that looks at
    /// its stdout (`cat`) or opens `/dev/fd/1` may do so with a pipe, and not with the
    /// log, which no profile grants. The log holds everything, as with [`Launch::run`]: the
    /// builder reads Cargo's messages from it.
    pub(super) fn run_whole(
        self,
        cmd: &Command,
        spec: CapSpec,
        log: &Path,
        cancel: &Cancel,
    ) -> StepRun {
        self.piped(cmd, spec, log, cancel, u64::MAX, None)
    }

    /// [`Launch::run`] for a child that must not hold the supervisor's log (hgl-ai#559
    /// A5): its stdout and stderr are the write ends of one pipe, and a supervisor thread
    /// copies at most 64 MiB of it into `log`. The child never has a descriptor of the
    /// log file, which it could seek, truncate or keep after the build. The copier has
    /// ended and released `log` before this returns, even if a descendant holds the pipe.
    pub fn run_piped(self, cmd: &Command, spec: CapSpec, log: &Path, cancel: &Cancel) -> StepRun {
        self.piped(cmd, spec, log, cancel, PIPED_LOG_BYTES, None)
    }

    /// [`Launch::run_piped`] for a command whose stdout is read as data (hgl-ai#8164):
    /// `data` gets that alone. `log` gets what cap says, then the command's stderr.
    pub(super) fn run_split(
        mut self,
        cmd: &Command,
        spec: CapSpec,
        data: &Path,
        log: &Path,
        cancel: &Cancel,
    ) -> StepRun {
        use std::io::Seek as _;
        let prepared = (|| {
            let file = std::fs::File::create(log)?;
            let said = file.try_clone()?;
            let tmp = tempfile::tempdir()?;
            // The command opens this pipe itself, so it never holds the log. What it
            // writes is bounded while it runs, and follows what cap says.
            let pipe = tmp.path().join("stderr");
            let (reader, writer) = named_pipe(&pipe)?;
            self.roots.push(tmp.path().to_owned());
            self.diagnostics = Some(pipe);
            let errors = tempfile::tempfile()?;
            let copier = Copier::start(reader, Box::new(errors.try_clone()?), PIPED_LOG_BYTES);
            Ok::<_, io::Error>((file, said, tmp, writer, errors, copier))
        })();
        let (mut file, said, _tmp, writer, mut errors, copier) = match prepared {
            Ok(prepared) => prepared,
            Err(e) => {
                return StepRun {
                    cap: Some(spec.mem_bytes),
                    error: Some(format!("{}: {e}", log.display())),
                    ..StepRun::default()
                };
            }
        };
        let said = Some(Box::new(said) as Box<dyn io::Write + Send>);
        let mut r = self.piped(cmd, spec, data, cancel, PIPED_LOG_BYTES, said);
        let copied = copier.end().and_then(|()| {
            errors.rewind()?;
            io::copy(&mut errors, &mut file)
        });
        drop(writer);
        if let Err(e) = copied
            && r.error.is_none()
        {
            r.error = Some(format!("the log is not whole: {}: {e}", log.display()));
        }
        r
    }

    /// [`Launch::run_split`] for a short answer: also returns the command's stdout, at most
    /// 1 MiB of it. `log` ends with that stdout.
    pub(super) fn run_query(
        self,
        cmd: &Command,
        spec: CapSpec,
        log: &Path,
        cancel: &Cancel,
    ) -> (StepRun, String) {
        use std::io::{Read as _, Seek as _};
        let data = match tempfile::NamedTempFile::new() {
            Ok(data) => data,
            Err(e) => {
                let run = StepRun {
                    error: Some(format!("a file for the output: {e}")),
                    ..StepRun::default()
                };
                return (run, String::new());
            }
        };
        let mut r = self.run_split(cmd, spec, data.path(), log, cancel);
        let answer = (|| {
            let mut data = data.reopen()?;
            let mut log = std::fs::File::options().append(true).open(log)?;
            io::copy(&mut data, &mut log)?;
            data.rewind()?;
            let mut bytes = Vec::new();
            data.take(1 << 20).read_to_end(&mut bytes)?;
            Ok::<_, io::Error>(String::from_utf8_lossy(&bytes).into_owned())
        })();
        let answer = answer.unwrap_or_else(|e| {
            r.error
                .get_or_insert_with(|| format!("reading the output: {e}"));
            String::new()
        });
        (r, answer)
    }

    /// `log` keeps at most `most` bytes. One that cannot be written is an error. What cap
    /// says goes to `said`, or else to `log` too.
    fn piped(
        self,
        cmd: &Command,
        spec: CapSpec,
        log: &Path,
        cancel: &Cancel,
        most: u64,
        said: Option<Box<dyn io::Write + Send>>,
    ) -> StepRun {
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
        // Both ends close on exec: the child gets only the write end, as its stdout and
        // stderr.
        let (reader, writer) = match std::io::pipe() {
            Ok(p) => p,
            Err(e) => {
                r.error = Some(format!("a pipe for the output: {e}"));
                return r;
            }
        };
        if let Err(e) = rustix::fs::fcntl_setfl(&reader, rustix::fs::OFlags::NONBLOCK) {
            r.error = Some(format!("a pipe for the output: {e}"));
            return r;
        }
        let err: Box<dyn io::Write + Send> = match (said, writer.try_clone()) {
            (Some(said), _) => said,
            (None, Ok(w)) => Box::new(w),
            (None, Err(e)) => {
                r.error = Some(format!("a pipe for the output: {e}"));
                return r;
            }
        };
        #[cfg(target_os = "linux")]
        let sink: Box<dyn io::Write + Send> = match self.mounts.clone() {
            Some(mounts) => Box::new(super::mounts::Log::new(file, mounts)),
            None => Box::new(file),
        };
        #[cfg(not(target_os = "linux"))]
        let sink = Box::new(file);
        let copier = Copier::start(reader, sink, most);
        // The command, and with it this process's copies of the write end, is consumed
        // by the spawn.
        let mut r = self.capped(cmd, spec, writer.into(), err, cancel, r);
        if let Err(e) = copier.end()
            && r.error.is_none()
        {
            r.error = Some(format!("the log is not whole: {}: {e}", log.display()));
        }
        r
    }

    fn cap_command(&self, spec: &CapSpec) -> Command {
        #[cfg(all(test, feature = "integration"))]
        let program = std::path::Path::new("tests/support/cap")
            .canonicalize()
            .unwrap()
            .into_os_string();
        #[cfg(not(all(test, feature = "integration")))]
        let program = std::env::var_os("HGL_AI_CAP").unwrap_or_else(|| "cap".into());
        let ask = cap::Ask {
            time: spec.time,
            ..cap::Ask::new(spec.mem_bytes)
        };
        let mut command = cap::command(&program, &ask);
        command
            .args(["--profile", self.profile.name()])
            .arg("--kill-after")
            .arg(format!("{}s", spec.kill_after.as_secs()));
        if !spec.address_limit {
            command.arg("--no-address-limit");
        }
        mark_pooled(&mut command, spec.pooled);
        self.cap_paths(&mut command);
        command
    }

    fn cap_paths(&self, command: &mut Command) {
        for root in &self.roots {
            command.arg("--writable").arg(root);
        }
        for root in &self.readable {
            command.arg("--readable").arg(root);
        }
    }

    fn capped(
        mut self,
        cmd: &Command,
        spec: CapSpec,
        stdout: Stdio,
        stderr: Box<dyn io::Write + Send>,
        cancel: &Cancel,
        mut r: StepRun,
    ) -> StepRun {
        use std::io::Write;
        let build = super::build_stop();
        if build.stop.is_cancelled() {
            r.stopped = true;
            return r;
        }
        let mut command = self.cap_command(&spec);
        // Only cap writes its result stream. Redirect in a trusted shell
        // before exec, so even a detached child cannot inherit this pipe.
        command.args(["--", "/bin/sh", "-c"]);
        if let Some(path) = &self.diagnostics {
            command
                .arg(r#"file=$1; shift; exec "$@" 2>"$file""#)
                .arg("capture")
                .arg(path);
        } else {
            command.arg(r#"exec "$@" 2>&1"#).arg("step");
        }
        let tagged = self.tag(cmd);
        let cmd = &tagged;
        // Environment from a checkout only reaches the child, never cap's loader.
        command.arg("/usr/bin/env");
        for (k, v) in cmd.get_envs().filter(|(_, v)| v.is_none()) {
            let _ = v;
            command.arg("-u").arg(k);
        }
        for (k, v) in cmd.get_envs() {
            if let Some(v) = v {
                let mut pair = k.to_owned();
                pair.push("=");
                pair.push(v);
                command.arg(pair);
            }
        }
        command.arg(cmd.get_program()).args(cmd.get_args());
        if let Some(dir) = cmd.get_current_dir() {
            command.current_dir(dir);
        }
        if let Some(temp) = &self.temp {
            command
                .env("TMPDIR", temp)
                .env("TMP", temp)
                .env("TEMP", temp);
        }
        let mut gated = gate(&self.tag(&command));
        gated.stdin(Stdio::piped()).stdout(stdout);
        own_session(&mut gated);
        #[cfg(target_os = "linux")]
        if self.offline {
            super::resource::offline::restrict(&mut gated);
        }
        #[cfg(target_os = "linux")]
        if let Some(mounts) = &self.mounts
            && let Err(e) = mounts.install(&mut gated)
        {
            r.error = Some(format!("preparing private job mounts: {e}"));
            return r;
        }
        let mut cpu = None;
        let started = Instant::now();
        let result = (|| -> io::Result<()> {
            use std::io::Seek as _;
            let mut report = match &self.recorded {
                Some((held, _)) => held.cap_report()?,
                None => match &self.temp {
                    Some(temp) => tempfile::tempfile_in(temp)?,
                    None => tempfile::tempfile()?,
                },
            };
            report.write_all(WAITING)?;
            gated.stderr(report.try_clone()?);
            let Some(((mut child, pid), _hook)) = cancel.launch(|| {
                let child = gated.spawn()?;
                let pid = Arc::new(std::sync::Mutex::new(Some(child.id())));
                let active = pid.clone();
                Ok::<_, io::Error>(((child, pid), move || {
                    if let Some(pid) = *active.lock().unwrap() {
                        // SAFETY: the child cannot be reaped while the signal lock is held.
                        unsafe {
                            libc::kill(pid as i32, libc::SIGTERM);
                        }
                    }
                }))
            })?
            else {
                r.stopped = true;
                return Ok(());
            };
            drop(gated);
            let _signals = build_signals(&build, &pid);
            let permit = (|| -> io::Result<()> {
                if let Some((held, _)) = &mut self.recorded {
                    held.set_container(Container::Session {
                        sid: Some(child.id()),
                        leader: Some(leader_token(child.id())?),
                    })?;
                }
                if let Some(registration) = &self.registration {
                    registration.started(self.nonce().map(str::to_owned));
                }
                child.stdin.take().unwrap().write_all(b"go\n")
            })();
            if let Err(e) = permit {
                drop(child.stdin.take());
                let _ = wait_for_exit(&child);
                *pid.lock().unwrap() = None;
                let _ = child.wait();
                return Err(e);
            }
            self.released = true;
            r.launched = Some(started);
            let memory = self.sampler();
            // Sweep the session before reaping its leader.
            let exited = wait_for_exit(&child);
            r.ended = exited.is_ok().then(chrono::Utc::now);
            *pid.lock().unwrap() = None;
            r.held = memory.and_then(Sampler::finish);
            let swept = self.sweep(exited.is_ok().then_some(&child));
            let status = reap(&child);
            let line = report
                .rewind()
                .and_then(|()| past_gate(report))
                .and_then(|(_, report)| cap_output(report, stderr));
            if let Some((held, recorder)) = swept {
                let ended = status
                    .as_ref()
                    .is_ok_and(|(status, _)| command_ended(*status, &line));
                recorder.release(held, exited.is_ok() && ended);
            }
            exited?;
            let (status, used) = status?;
            cpu = Some(used);
            let status = status
                .code()
                .ok_or_else(|| io::Error::other("cap interrupted"))?;
            apply_reply(&mut r, status, line?)
        })();
        r.wall = started.elapsed();
        r.cpu = cpu;
        if cancel.is_cancelled() {
            r.stopped = true;
        } else if let Err(e) = result {
            r.error = Some(e.to_string());
            r.unreachable = r.launched.is_some();
        }
        r
    }
    /// Fetch with the account's Git configuration. Also returns the end of what Git wrote
    /// to stderr, as it is: it can name an address with a credential.
    pub(super) fn fetch_git(
        mut self,
        cmd: &Command,
        remaining: Duration,
        cancel: &Cancel,
    ) -> (StepRun, String) {
        self.profile = Profile::Fetch;
        let (config, cmd) = match self.configure_git(cmd, true) {
            Ok(configured) => configured,
            Err(e) => {
                let run = StepRun {
                    error: Some(e.to_string()),
                    ..StepRun::default()
                };
                return (run, String::new());
            }
        };
        let err = config.path().join("stderr");
        self.diagnostics = Some(err.clone());
        let spec = CapSpec::new(CAPTURE_MEM)
            .with_address_limit(false)
            .with_time(remaining.min(Duration::from_secs(30 * 60)));
        let run = self.capped(
            &cmd,
            spec,
            Stdio::null(),
            Box::new(io::sink()),
            cancel,
            StepRun::default(),
        );
        (run, last_lines(&err, 64 << 10).unwrap_or_default())
    }

    /// For small queries of job-controlled Git data. The child's cap does
    /// not cover the builder's buffer. Bound stdout and discard diagnostics.
    pub(super) fn capture_small_git(
        self,
        cmd: &Command,
        limit: u64,
        cancel: &Cancel,
    ) -> io::Result<String> {
        let output = self.git_output(cmd, limit, CAPTURE_TIME, cancel)?;
        if !output.status.success() {
            return Err(io::Error::other("Git query failed"));
        }
        small_output(output.stdout.as_slice(), limit)
    }

    /// Read the account's Git configuration as for a command in the checkout `dir`, where
    /// the command itself runs in the clone that the checkout shares.
    pub(super) fn git_config_from(mut self, dir: &Path) -> Self {
        self.config_dir = Some(dir.to_owned());
        self
    }

    /// The lines that the captured command takes.
    pub(super) fn with_input(mut self, lines: super::Lines<'_>) -> Self {
        let takes = lines.shell("\"$@\"");
        let script = format!("lines=$1; shift; printf '%s\\n' \"$lines\" | {takes}");
        let text = lines.text().trim_end_matches('\n');
        self.input = Some((script, text.to_owned()));
        self
    }

    pub fn capture(self, cmd: &Command) -> io::Result<Output> {
        if self.recorded.is_none() {
            let fed = self.input.as_ref().map(|input| feed(cmd, input));
            let cmd = fed.as_ref().unwrap_or(cmd);
            return busy_retry(|| self.tag(cmd).stdin(Stdio::null()).output());
        }
        self.git_output(cmd, 64 << 20, CAPTURE_TIME, &Cancel::default())
    }

    /// [`Launch::capture`] with a limit of its own, which a cancel ends.
    pub(super) fn capture_within(
        self,
        cmd: &Command,
        time: Duration,
        cancel: &Cancel,
    ) -> io::Result<Output> {
        self.git_output(cmd, 64 << 20, time, cancel)
    }

    /// `cmd` with its Git configuration in a private directory of this launch. The
    /// account's own is in its home, which cap does not grant: Git stops where such a
    /// file exists and cannot be read.
    fn configure_git(
        &mut self,
        cmd: &Command,
        network: bool,
    ) -> io::Result<(tempfile::TempDir, Command)> {
        let tmp = tempfile::tempdir()?;
        let config = tmp.path().join("gitconfig");
        let dir = self.config_dir.as_deref().or(cmd.get_current_dir());
        write_git_config(cmd, dir, &config, network)?;
        self.roots.push(tmp.path().to_owned());
        let mut cmd = copy(cmd);
        cmd.env("GIT_CONFIG_GLOBAL", config)
            .env("GIT_CONFIG_NOSYSTEM", "1");
        Ok((tmp, cmd))
    }

    fn git_output(
        mut self,
        cmd: &Command,
        limit: u64,
        time: Duration,
        cancel: &Cancel,
    ) -> io::Result<Output> {
        use std::io::{Read, Seek};
        use std::os::unix::process::ExitStatusExt;
        let names = |verbs: &[&str]| cmd.get_args().any(|a| verbs.iter().any(|v| a == *v));
        let fetch = names(&["fetch", "clone", "ls-remote"]);
        if fetch {
            self.profile = Profile::Fetch;
        }
        // A caller whose command writes its working directory names it.
        if let Some(dir) = cmd.get_current_dir()
            && !self
                .roots
                .iter()
                .chain(&self.readable)
                .any(|root| dir.starts_with(root))
        {
            self.readable.push(dir.to_owned());
        }
        let (tmp, mut cmd) = self.configure_git(cmd, fetch || names(&["submodule"]))?;
        if let Some(input) = self.input.take() {
            cmd = feed(&cmd, &input);
        }
        let err = tmp.path().join("stderr");
        self.diagnostics = Some(err.clone());
        let mut file = tempfile::tempfile()?;
        let run = self.capped(
            &cmd,
            CapSpec::new(CAPTURE_MEM)
                .with_address_limit(false)
                .with_time(time),
            file.try_clone()?.into(),
            Box::new(io::sink()),
            cancel,
            StepRun::default(),
        );
        if run.stopped || run.limit.is_some() || run.error.is_some() {
            return Err(io::Error::other(
                run.error.unwrap_or_else(|| "Git stopped".into()),
            ));
        }
        let status = std::process::ExitStatus::from_raw(
            run.exit
                .ok_or_else(|| io::Error::other("no Git exit status"))?
                << 8,
        );
        file.rewind()?;
        let mut stdout = Vec::new();
        file.take(limit + 1).read_to_end(&mut stdout)?;
        if stdout.len() as u64 > limit {
            return Err(io::Error::other("Git output exceeded the byte limit"));
        }
        let mut stderr = Vec::new();
        std::fs::File::open(err)?
            .take(1 << 20)
            .read_to_end(&mut stderr)?;
        Ok(Output {
            status,
            stdout,
            stderr,
        })
    }

    /// End what is left in the command's session. The record is the caller's to release.
    fn sweep(&mut self, child: Option<&std::process::Child>) -> Option<(Held, Arc<Recorder>)> {
        let (held, recorder) = self.recorded.take()?;
        let record = held.record();
        if let Container::Session {
            sid: Some(sid),
            leader,
        } = record.container
        {
            let session = container::Session {
                sid,
                leader,
                nonce: &record.nonce,
            };
            if let Some(child) = child {
                container::empty_child_session(&session, child, GRACE);
            } else {
                container::empty_session(&session, GRACE);
            }
        }
        Some((held, recorder))
    }
}
impl Drop for Launch {
    fn drop(&mut self) {
        if let Some((held, recorder)) = self.sweep(None) {
            recorder.release(held, !self.released);
        }
    }
}

/// The whole lines in the last `most` bytes of `file`. A part of a line is left out, since
/// it could hold the end of a secret whose start is not there to tell it.
fn last_lines(file: &Path, most: u64) -> io::Result<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(file)?;
    let cut = file.metadata()?.len().saturating_sub(most);
    file.seek(SeekFrom::Start(cut))?;
    let mut bytes = Vec::new();
    file.take(most).read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    let whole = match cut {
        0 => text.as_ref(),
        _ => text.split_once('\n').map_or("", |(_, rest)| rest),
    };
    Ok(whole.to_owned())
}

/// Keep the PID pinned with WNOWAIT until both hooks are disarmed. A stopped cap
/// cannot act on TERM or enforce its own time limit until continued.
fn build_signals(
    build: &super::BuildStop,
    pid: &Arc<std::sync::Mutex<Option<u32>>>,
) -> [super::Hook; 2] {
    let signal = |stop: &Cancel, signal| {
        let pid = pid.clone();
        stop.hook(move || {
            if let Some(pid) = *pid.lock().unwrap() {
                // SAFETY: the signal lock prevents reaping and PID reuse.
                unsafe {
                    libc::kill(pid as i32, signal);
                    if signal == libc::SIGTERM {
                        libc::kill(pid as i32, libc::SIGCONT);
                    }
                }
            }
        })
    };
    [
        signal(&build.stop, libc::SIGTERM),
        signal(&build.kill, libc::SIGKILL),
    ]
}

fn own_session(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: setsid is async signal safe and has no arguments.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
}

mod unit;

fn wait_for_exit(child: &std::process::Child) -> io::Result<()> {
    loop {
        let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::uninit();
        // SAFETY: waitid writes the output buffer. WNOWAIT keeps our child
        // unreaped until cancellation has been disarmed and the session swept.
        let rc = unsafe {
            libc::waitid(
                libc::P_PID,
                child.id(),
                info.as_mut_ptr(),
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if rc == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}
enum CapReply {
    Result(cap::Outcome),
    Error(String),
}
pub(super) fn remote_reply(r: &mut StepRun, status: i32, bytes: &[u8]) -> io::Result<()> {
    r.exit = None;
    apply_reply(r, status, cap_output(bytes, io::sink())?)
}

fn apply_reply(r: &mut StepRun, status: i32, reply: CapReply) -> io::Result<()> {
    let outcome = match reply {
        CapReply::Result(outcome) => outcome,
        CapReply::Error(message) if matches!(status, 1 | 2 | 125..=127) => {
            r.launched = None;
            r.error = Some(crate::redact::single_line(&message, 240));
            return Ok(());
        }
        CapReply::Error(_) => return Err(io::Error::other("cap error status mismatch")),
    };
    if status != outcome.status {
        return Err(io::Error::other("cap status mismatch"));
    }
    if !outcome.admitted {
        r.launched = None;
        let message = outcome
            .text
            .as_deref()
            .unwrap_or("cap did not admit command");
        r.error = Some(crate::redact::single_line(message, 240));
        return Ok(());
    }
    if outcome.started == Some(false) {
        r.launched = None;
        r.error = Some("cap could not start command".into());
        return Ok(());
    }
    if outcome.method == Some(cap::Method::Scope)
        && outcome.oom_kills.unwrap_or(0) > 0
        && outcome.local_oom == Some(false)
    {
        r.error = Some(crate::build::HOST_OOM.into());
        return Ok(());
    }
    r.peak = outcome.peak_bytes;
    r.exit = Some(status);
    r.stopped = outcome.stopped;
    r.limit = if outcome.memory_limit {
        Some("memory")
    } else if outcome.time_limit {
        Some("time")
    } else {
        None
    };
    Ok(())
}

/// Whether the end of cap and what it said show that its command has ended or never ran.
/// The command is in a session of its own, where it can outlive cap. After a signal, TERM
/// too, only [`Dead::finished`] can tell.
fn command_ended(status: std::process::ExitStatus, reply: &io::Result<CapReply>) -> bool {
    match (status.code(), reply) {
        // cap gives it last, once it has cleaned up.
        (Some(_), Ok(CapReply::Result(_))) => true,
        // Bad arguments, no room on the host, or a command that could not be started. A 1
        // is for all else, also for processes that are still there after their KILL.
        (Some(2 | 125 | 126 | 127), Ok(CapReply::Error(_))) => true,
        _ => false,
    }
}

/// If cap's messages end with its result: whether it ran the command in a scope.
pub(super) fn cap_result(report: impl io::Read) -> Option<bool> {
    match cap_output(report, io::sink()) {
        Ok(CapReply::Result(outcome)) => Some(outcome.method == Some(cap::Method::Scope)),
        _ => None,
    }
}

fn cap_output(mut reader: impl io::Read, mut dest: impl io::Write) -> io::Result<CapReply> {
    let mut bytes = [0; 8192];
    let mut line = Vec::new();
    let mut result = None;
    let mut invalid = false;
    let mut diagnostic = None;
    let mut long_line = false;
    loop {
        let n = reader.read(&mut bytes)?;
        if n == 0 {
            break;
        }
        for &b in &bytes[..n] {
            if result.is_some() {
                invalid = true;
            }
            if b == b'\n' {
                if !long_line && let Ok(text) = std::str::from_utf8(&line) {
                    match cap::read_line(text) {
                        Some(cap::Line::Result(outcome)) => result = Some(outcome),
                        Some(cap::Line::Soft(_) | cap::Line::Waiting(_)) => {
                            let _ = dest.write_all(&line);
                            let _ = dest.write_all(b"\n");
                        }
                        None if is_cap_result(text) => invalid = true,
                        None => {
                            if !line.is_empty() {
                                diagnostic = Some(text.to_owned());
                            }
                            let _ = dest.write_all(&line);
                            let _ = dest.write_all(b"\n");
                        }
                    }
                } else {
                    if !line.is_empty() {
                        diagnostic = Some(String::from_utf8_lossy(&line).into_owned());
                    }
                    let _ = dest.write_all(&line);
                    let _ = dest.write_all(b"\n");
                }
                line.clear();
                long_line = false;
            } else {
                if line.len() == 65536 {
                    let _ = dest.write_all(&line);
                    line.clear();
                    long_line = true;
                }
                line.push(b);
            }
        }
    }
    let _ = dest.write_all(&line);
    if result.is_none()
        && !invalid
        && let Some(d) = diagnostic
    {
        return Ok(CapReply::Error(d));
    }
    result
        .map(CapReply::Result)
        .filter(|_| !invalid)
        .ok_or_else(|| io::Error::other("missing or invalid final cap result"))
}

fn is_cap_result(text: &str) -> bool {
    text.trim_start().starts_with('{')
        && serde_json::from_str::<serde_json::Value>(text)
            .ok()
            .is_some_and(|v| v["cap"] == "result")
}
/// The start token of a session's leader that waits behind its gate. macOS can answer
/// `ESRCH` for a child in the moment after it started (seen on a builder): the gate
/// cannot exit before it is released, so the read is tried again for a short while.
pub(crate) fn leader_token(pid: u32) -> io::Result<u64> {
    let mut tries = 0;
    loop {
        match crate::procs::Process::open(pid).and_then(|p| p.start_token()) {
            Ok(token) => return Ok(token),
            Err(e) if tries < 200 && e.raw_os_error() == Some(libc::ESRCH) => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => return Err(e),
        }
    }
}

/// What a session's leader runs first: it waits for its owner's word on stdin, then
/// becomes the command; on end of file (the owner gone) it runs nothing. It says which
/// where cap reports ([`past_gate`]), and runs nothing if it cannot.
const GATE: &str = r#"IFS= read -r go && [ "$go" = go ] || { echo 'hgl-ai-gate: closed' >&2; exit 125; }; echo 'hgl-ai-gate: open' >&2 && exec "$@" </dev/null"#;

/// What the owner writes at the start of the report before it starts the gate. A gate that
/// is gone and has added nothing never became cap, however it ended.
const WAITING: &[u8] = b"hgl-ai-gate: waiting\n";
const CLOSED: &[u8] = b"hgl-ai-gate: closed\n";
const OPEN: &[u8] = b"hgl-ai-gate: open\n";

/// What a report says of the gate.
pub(super) enum Gate {
    /// It has not had its owner's word, or not acted on it yet.
    Waiting,
    /// It ended, and never became cap.
    Closed,
    /// It became cap, or the report does not say.
    Open,
}

/// What `report` says of the gate, and the rest, which is cap's.
pub(super) fn past_gate(mut report: impl io::Read) -> io::Result<(Gate, impl io::Read)> {
    use io::Read as _;
    let mut start = Vec::new();
    let most = WAITING.len() + CLOSED.len() + 1;
    (&mut report).take(most as u64).read_to_end(&mut start)?;
    let noted = start.strip_prefix(WAITING);
    let gate = match noted {
        Some([]) => Gate::Waiting,
        _ if noted.unwrap_or(&start) == CLOSED => Gate::Closed,
        _ => Gate::Open,
    };
    let rest = noted.and_then(|said| said.strip_prefix(OPEN));
    let rest = rest.unwrap_or(&start).to_vec();
    Ok((gate, io::Cursor::new(rest).chain(report)))
}

/// Set on cap alone: what a recipe or a checkout sets reaches only cap's child.
fn mark_pooled(cap: &mut Command, pooled: bool) {
    if pooled {
        cap.env(POOLED_ENV, "1");
    } else {
        cap.env_remove(POOLED_ENV);
    }
}

/// `cmd` behind [`GATE`]: the same program, arguments, environment and directory.
fn gate(cmd: &Command) -> Command {
    let mut g = Command::new("/bin/sh");
    g.arg("-c")
        .arg(GATE)
        .arg("hgl-ai-gate")
        .arg(cmd.get_program())
        .args(cmd.get_args());
    for (k, v) in cmd.get_envs() {
        match v {
            Some(v) => g.env(k, v),
            None => g.env_remove(k),
        };
    }
    if let Some(d) = cmd.get_current_dir() {
        g.current_dir(d);
    }
    g
}

/// A program exec'd while it is open for writing fails with ETXTBSY before it runs
/// (hgl-ai#1083): nothing ran, so a retry is side-effect-free.
fn busy_retry(mut start: impl FnMut() -> io::Result<Output>) -> io::Result<Output> {
    let mut busy = None;
    for _ in 0..200 {
        match start() {
            Err(e) if e.kind() == io::ErrorKind::ExecutableFileBusy => {
                busy = Some(e);
                std::thread::yield_now();
            }
            other => return other,
        }
    }
    Err(busy.unwrap_or_else(|| io::Error::other("busy")))
}

/// Reap `child` with the user and system time of it and what it reaped.
/// RUSAGE_CHILDREN would also count the steps of other runs. The caller has
/// closed its stdin and does not wait on it again.
fn reap(child: &std::process::Child) -> io::Result<(std::process::ExitStatus, Duration)> {
    use std::os::unix::process::ExitStatusExt;
    let mut status = 0;
    // SAFETY: a zeroed rusage is a valid value.
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    loop {
        // SAFETY: this is our own unreaped child. Both outputs are valid to write.
        let rc = unsafe { libc::wait4(child.id() as libc::pid_t, &mut status, 0, &mut ru) };
        if rc >= 0 {
            break;
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    let tv = |t: libc::timeval| {
        Duration::from_secs(t.tv_sec.max(0) as u64) + Duration::from_micros(t.tv_usec.max(0) as u64)
    };
    Ok((
        std::process::ExitStatus::from_raw(status),
        tv(ru.ru_utime) + tv(ru.ru_stime),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// hgl-ai#2999: credentials reach a command that uses the network and no other.
    #[test]
    fn only_a_network_command_gets_more_than_safe_directories() {
        let list = b"system\0safe.directory\n/srv\0global\0include.path\ncredentials\0\
            global\0http.https://forge.test/.extraheader\nBearer \"a\\b\"\nc\0\
            global\0core.bare\0command\0user.name\nn\0local\0user.name\nl\0";
        let text = |network| String::from_utf8(git_config(list, network).unwrap()).unwrap();
        let safe = "[safe]\n\tdirectory = \"/srv\"\n";
        assert_eq!(text(false), safe);
        assert_eq!(
            text(true),
            format!(
                "{safe}[http \"https://forge.test/\"]\n\textraheader = \
                 \"Bearer \\\"a\\\\b\\\"\\nc\"\n[core]\n\tbare\n"
            )
        );
        assert_eq!(git_config(b"", true), Some(Vec::new()));
        assert_eq!(git_config(b"global\0", true), None);
        assert_eq!(git_config(b"global\0a.b\nc", true), None);
    }

    crate::integration_items!("src_exec_launch_tests.rs");

    #[test]
    fn launch_failures_and_host_oom_are_not_build_failures() {
        let mut run = StepRun::default();
        let line = b"hgl-ai cap: cannot start\n";
        apply_reply(&mut run, 126, cap_output(&line[..], io::sink()).unwrap()).unwrap();
        assert!(run.exit.is_none() && run.error.unwrap().contains("cannot start"));
        for (started, local) in [(false, false), (true, false), (true, true)] {
            let line = format!(
                "{}\n",
                serde_json::json!({"cap":"result","status":137,"command_status":137,"method":"scope",
                    "started":started,"memory_limit":local,"time_limit":false,"stopped":false,
                    "oom_kills":1,"local_oom":local})
            );
            let mut run = StepRun::default();
            apply_reply(
                &mut run,
                137,
                cap_output(line.as_bytes(), io::sink()).unwrap(),
            )
            .unwrap();
            if !started {
                assert!(run.exit.is_none() && run.error.unwrap().contains("start"))
            } else if !local {
                assert_eq!(run.error.as_deref(), Some(crate::build::HOST_OOM))
            } else {
                assert_eq!(run.limit, Some("memory"))
            }
        }
    }

    /// cmd.cap.run.v2 and v3: 125 with an error or `admitted: false` is cap's own,
    /// with an admitted result the command's.
    #[tokio::test(start_paused = true)]
    async fn a_cap_that_was_not_admitted_did_not_launch_the_step() {
        let reply = |bytes: &[u8]| {
            let mut run = StepRun {
                launched: Some(tokio::time::Instant::now().into_std()),
                ..StepRun::default()
            };
            let reply = cap_output(bytes, io::sink()).unwrap();
            apply_reply(&mut run, 125, reply).unwrap();
            run
        };
        let why = "hgl-ai cap: a cap of 500G never fits this host; the command did not run";
        let run = reply(format!("{why}\n").as_bytes());
        assert!(run.launched.is_none() && run.exit.is_none(), "{run:?}");
        assert_eq!(run.error.as_deref(), Some(why));

        let v3_refused = format!(
            "{}\n",
            serde_json::json!({
                "cap": "result",
                "status": 125,
                "admitted": false,
                "waited_ms": 1800000,
                "memory_limit": false,
                "time_limit": false,
                "stopped": false,
                "text": why,
            })
        );
        let run = reply(v3_refused.as_bytes());
        assert!(run.launched.is_none() && run.exit.is_none(), "{run:?}");
        assert_eq!(run.error.as_deref(), Some(why));

        let v3_refused_no_text = br#"{"cap":"result","status":125,"admitted":false,"waited_ms":0,"memory_limit":false,"time_limit":false,"stopped":false}
"#;
        let run = reply(v3_refused_no_text);
        assert!(run.launched.is_none() && run.exit.is_none(), "{run:?}");
        assert_eq!(run.error.as_deref(), Some("cap did not admit command"));

        let own = br#"{"cap":"result","status":125,"command_status":125,"method":"scope","memory_limit":false,"time_limit":false,"stopped":false}
"#;
        let run = reply(own);
        assert!(run.launched.is_some() && run.error.is_none(), "{run:?}");
        assert_eq!(run.exit, Some(125));
    }

    #[test]
    fn cap_output_handles_v3_waiting_soft_and_rejects_malformed_results() {
        let waiting = concat!(
            r#"{"cap":"waiting","why":"total","ask":1073741824,"counted":4294967296,"#,
            r#""total":4294967296,"available":1073741824,"ahead":0,"waited_ms":0,"#,
            r#""text":"hgl-ai cap: waiting for memory"}"#,
            "\n"
        );
        let soft = r#"{"cap":"soft","limit":"time","soft":"10m","text":"hgl-ai cap: soft time"}
"#;
        let ok_result = concat!(
            r#"{"cap":"result","status":0,"command_status":0,"admitted":true,"waited_ms":500,"#,
            r#""method":"scope","memory_limit":false,"time_limit":false,"stopped":false,"#,
            r#""peak_bytes":2048,"held_peak_bytes":1024}"#,
            "\n"
        );

        let stream = format!("{waiting}{soft}{ok_result}");
        let mut logged = Vec::new();
        let reply = cap_output(stream.as_bytes(), &mut logged).unwrap();
        let mut run = StepRun::default();
        apply_reply(&mut run, 0, reply).unwrap();
        assert_eq!(run.exit, Some(0));
        assert_eq!(run.peak, Some(2048));
        assert_eq!(
            String::from_utf8(logged).unwrap(),
            format!("{waiting}{soft}")
        );

        // Waiting or soft lines without a final result or plain-text error are incomplete.
        assert!(cap_output(waiting.as_bytes(), io::sink()).is_err());
        assert!(cap_output(soft.as_bytes(), io::sink()).is_err());

        // Malformed result records must fail rather than falling back to CapReply::Error.
        for bad in [
            "{\"cap\":\"result\",\"status\":0}\n",
            "{\"cap\":\"result\",\"status\":1,\"command_status\":2,\"memory_limit\":false,\"time_limit\":false,\"stopped\":false}\n",
            "{\"cap\":\"result\",\"status\":125,\"command_status\":125,\"admitted\":false,\"waited_ms\":0,\"memory_limit\":false,\"time_limit\":false,\"stopped\":false}\n",
            &format!("{ok_result}extra\n"),
        ] {
            assert!(
                cap_output(bad.as_bytes(), io::sink()).is_err(),
                "accepted malformed result: {bad}"
            );
        }
    }

    /// hgl-ai#8164: the pipe has no end before the child opens it, and the copy is bounded.
    #[test]
    fn a_named_pipe_is_copied_up_to_its_bound() {
        use std::io::{Read as _, Seek as _, Write as _};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stderr");
        let (reader, held) = named_pipe(&path).unwrap();
        let mut log = tempfile::tempfile().unwrap();
        let copier = Copier::start(reader, Box::new(log.try_clone().unwrap()), 8);
        let mut child = std::fs::File::options().write(true).open(&path).unwrap();
        child.write_all(b"tar: an error").unwrap();
        copier.end().unwrap();
        drop((held, child));
        let mut text = String::new();
        log.rewind().unwrap();
        log.read_to_string(&mut text).unwrap();
        assert_eq!(text, "tar: an ");
    }

    #[test]
    fn the_end_of_a_file_has_whole_lines_only() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let end = |text: &str| {
            std::fs::write(file.path(), text).unwrap();
            last_lines(file.path(), 8).unwrap()
        };
        assert_eq!(end("a\nb\n"), "a\nb\n");
        assert_eq!(end("https://secret\nb\nc\n"), "b\nc\n");
        assert_eq!(end("one long line"), "");
    }

    #[test]
    fn only_a_pooled_step_tells_cap_so_and_the_gate_keeps_it() {
        for (pooled, value) in [(true, Some("1")), (false, None)] {
            let mut cap = Command::new("cap");
            cap.env(POOLED_ENV, "forged");
            mark_pooled(&mut cap, pooled);
            let gated = gate(&cap);
            let found = gated.get_envs().find(|(k, _)| *k == POOLED_ENV).unwrap();
            assert_eq!(found.1.and_then(|v| v.to_str()), value);
        }
    }

    /// hgl-ai#5076: a full host neither holds back nor refuses the probe.
    #[test]
    fn the_probe_asks_the_host_for_no_memory() {
        for (program, prefix) in [("cap", &[][..]), ("hgl-ai", &["cap"][..])] {
            let cmd = probe(program);
            let marked = cmd.get_envs().find(|(k, _)| *k == POOLED_ENV);
            assert_eq!(marked.and_then(|(_, v)| v?.to_str()), Some("1"));
            let args: Vec<_> = cmd.get_args().map(|a| a.to_str().unwrap()).collect();
            let mut expected = prefix.to_vec();
            expected.extend([
                "1073741824B",
                "--time",
                "10s",
                "--profile",
                "build",
                "--",
                "/usr/bin/true",
            ]);
            assert_eq!(args, expected, "{program}");
        }
    }

    #[test]
    fn cap_command_builds_arguments_through_the_kit_client() {
        let dir = tempfile::tempdir().unwrap();
        let read_dir = dir.path().join("read");
        let launch = Launcher::unrecorded()
            .start("fetch", &[dir.path()], &[&read_dir])
            .unwrap();
        let spec = CapSpec::new(2 << 30)
            .with_time(Duration::from_millis(1500))
            .with_kill_after(Duration::from_secs(7))
            .with_address_limit(false)
            .with_pooled(true);
        let cmd = launch.cap_command(&spec);
        let args: Vec<_> = cmd.get_args().map(|a| a.to_str().unwrap()).collect();
        let rest = args.strip_prefix(&["cap"]).unwrap_or(&args);
        assert_eq!(
            rest,
            [
                "2147483648B",
                "--time",
                "2s",
                "--profile",
                "fetch",
                "--kill-after",
                "7s",
                "--no-address-limit",
                "--writable",
                dir.path().to_str().unwrap(),
                "--readable",
                read_dir.to_str().unwrap(),
            ]
        );
        let pooled = cmd.get_envs().find(|(k, _)| *k == POOLED_ENV);
        assert_eq!(pooled.and_then(|(_, v)| v?.to_str()), Some("1"));
    }

    #[test]
    fn a_limited_git_read_rejects_truncation_and_stops_at_the_extra_byte() {
        assert_eq!(small_output(&b"1.2.3"[..], 5).unwrap(), "1.2.3");
        let mut data = &b"1.2.3.extra"[..];
        assert!(small_output(&mut data, 5).is_err());
        assert_eq!(data, b"extra");
    }

    /// The modules of the local executor and of the lane that drives it, each read for
    /// a child started, or a process signalled, other than through this launcher and its
    /// records' containers (BUILD-19). Code under
    /// `#[cfg(test)]` is not read.
    const MODULES: [(&str, &str); 11] = [
        ("exec/mod.rs", include_str!("mod.rs")),
        ("exec/mounts.rs", include_str!("mounts.rs")),
        ("exec/local.rs", include_str!("local.rs")),
        (
            "exec/local/hgraph_sdk.rs",
            include_str!("local/hgraph_sdk.rs"),
        ),
        (
            "exec/local/hgraph_sdk/cache.rs",
            include_str!("local/hgraph_sdk/cache.rs"),
        ),
        ("exec/toolchain.rs", include_str!("toolchain.rs")),
        ("exec/fetch.rs", include_str!("fetch.rs")),
        ("exec/source.rs", include_str!("source.rs")),
        ("exec/record.rs", include_str!("record.rs")),
        ("driver.rs", include_str!("../driver.rs")),
        ("lock.rs", include_str!("../lock.rs")),
    ];

    /// What starts a process, or runs one through a runner that records nothing, and
    /// what signals one other than through its record's container (BUILD-19: signals
    /// need ownership).
    const STARTS: [&str; 15] = [
        ".spawn(",
        ".output(",
        ".status(",
        "CapCommand::new(",
        "crate::cap::run(",
        "run_with(",
        "fork(",
        "posix_spawn",
        "run_capped(",
        "run_capped_piped(",
        "libc::kill(",
        "killpg(",
        ".kill()",
        ".signal(",
        "Process::open(",
    ];

    /// Starts that are not builder commands: `build shell` (BUILD-14), which is never
    /// recorded nor killed, and the read-only probe of a tool's version. (The rustup
    /// query `crate::cache::fetch_env::resolve_rust` makes is read-only too:
    /// `RUSTUP_AUTO_INSTALL=0`.)
    const ALLOWED: [(&str, &str); 2] = [("exec/local.rs", "shell"), ("exec/local.rs", "version")];

    /// `(module, function, line)` of each start outside the launcher.
    fn direct_starts(module: &str, text: &str) -> Vec<(String, String, String)> {
        let mut found = Vec::new();
        let mut function = String::new();
        for line in text.lines() {
            let t = line.trim_start();
            if line.starts_with("#[cfg(test)]") || line.starts_with("#[cfg(all(test") {
                break;
            }
            if t.starts_with("//") {
                continue;
            }
            if let Some(i) = t.find("fn ") {
                let head = &t[..i];
                if [
                    "",
                    "pub ",
                    "pub(crate) ",
                    "pub(super) ",
                    "async ",
                    "pub async ",
                    "unsafe ",
                ]
                .contains(&head)
                {
                    function = t[i + 3..]
                        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                        .next()
                        .unwrap_or_default()
                        .to_owned();
                }
            }
            let start = STARTS.iter().any(|s| {
                t.match_indices(s).any(|(at, _)| {
                    let after = t[at + s.len()..].trim_start();
                    // A definition of an unrecorded runner is not a start of one, nor is
                    // an async task or a thread.
                    !t[..at].ends_with("fn ")
                        && !(*s == ".spawn("
                            && (after.starts_with("async") || after.starts_with("move")))
                })
            });
            if start && !ALLOWED.contains(&(module, function.as_str())) {
                found.push((module.to_owned(), function.clone(), t.to_owned()));
            }
        }
        found
    }

    #[test]
    fn direct_spawn_is_only_in_the_launcher() {
        // B2a's worktree fetch (hgl-ai#1321) is read here: it runs through
        // `Executor::git`, which the launcher records.
        assert!(MODULES[0].1.contains("fn fetch_worktree("));
        assert!(
            MODULES[0]
                .1
                .contains("fetch_worktree(h, clone, source, &c.head)")
        );
        let found: Vec<_> = MODULES
            .iter()
            .flat_map(|(module, text)| direct_starts(module, text))
            .collect();
        assert!(
            found.is_empty(),
            "children started other than through exec::launch: {found:#?}"
        );
    }

    /// The check itself finds each way a child could start, and leaves the allowed ones.
    #[test]
    fn the_spawn_check_finds_a_direct_start() {
        let text = r#"
fn checkout() {
    let o = Command::new("git").arg("fetch").output();
    // a comment: cmd.spawn()
}
pub(crate) fn evict(c: &Command) {
    let child = CapCommand::new(spec, c).spawn();
    run_capped(&c, spec, log, cancel);
    tasks.spawn(async move { lane_loop().await });
}
fn stop(pid: i32) {
    unsafe { libc::kill(pid, libc::SIGKILL) };
}
pub fn run_capped(cmd: &Command) -> StepRun {
    launch.run(cmd)
}
fn shell() {
    c.status()
}
#[cfg(test)]
mod tests {
    fn t() { Command::new("x").status(); }
}
"#;
        let found = direct_starts("exec/local.rs", text);
        let functions: Vec<_> = found.iter().map(|(_, f, _)| f.as_str()).collect();
        assert_eq!(
            functions,
            ["checkout", "evict", "evict", "stop"],
            "{found:#?}"
        );
        assert_eq!(
            direct_starts("exec/mod.rs", text).len(),
            5,
            "shell is allowed in local.rs only"
        );
    }

    /// hgl-ai#4609: the child writes its last output and ends right after the copier found
    /// the pipe empty. An interrupted read is tried again, and a failed one is an error.
    #[test]
    fn the_copier_reads_what_came_between_an_empty_pipe_and_the_end() {
        use std::sync::atomic::{AtomicBool, Ordering};
        struct Pipe<'a>(Vec<io::Result<&'static [u8]>>, &'a AtomicBool);
        impl io::Read for Pipe<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let next = self.0.remove(0);
                if matches!(&next, Err(e) if e.kind() == io::ErrorKind::WouldBlock) {
                    self.1.store(true, Ordering::Release);
                    std::thread::current().unpark();
                }
                next.map(|text| {
                    buf[..text.len()].copy_from_slice(text);
                    text.len()
                })
            }
        }
        let empty = || Err(io::ErrorKind::WouldBlock.into());
        let copy = |reads| {
            let (finish, mut log) = (AtomicBool::new(false), Vec::new());
            let copied = copy_output(&mut Pipe(reads, &finish), &mut log, 8, &finish);
            (log, copied.map_err(|e| e.to_string()))
        };
        let interrupted = Err(io::ErrorKind::Interrupted.into());
        let reads = vec![Ok(&b"one "[..]), empty(), interrupted, Ok(b"two"), empty()];
        assert_eq!(copy(reads), (b"one two".to_vec(), Ok(())));

        let (log, copied) = copy(vec![Ok(b"one"), Err(io::Error::other("broken"))]);
        assert_eq!(log, b"one");
        assert_eq!(copied.unwrap_err(), "reading the output: broken");
    }

    #[test]
    fn a_tagged_command_carries_the_nonce_through_env_i() {
        let dir = tempfile::tempdir().unwrap();
        let launcher = Launcher::recorded(dir.path().join("records"), Method::Rlimit);
        let launch = launcher.start("step", &[dir.path()], &[]).unwrap();
        let nonce = launch.nonce().unwrap().to_owned();
        assert!(container::valid_nonce(&nonce));
        let mut env_i = Command::new("/usr/bin/env");
        env_i
            .args(["-i", "PATH=/bin", "/bin/sh", "-c", "true"])
            .current_dir(dir.path());
        let tagged = launch.tag(&env_i);
        let args: Vec<_> = tagged
            .get_args()
            .map(|a| a.to_str().unwrap().to_owned())
            .collect();
        assert_eq!(args[..2], ["-i".to_owned(), format!("{NONCE_ENV}={nonce}")]);
        assert_eq!(args[2..], ["PATH=/bin", "/bin/sh", "-c", "true"]);
        assert_eq!(tagged.get_current_dir(), Some(dir.path()));
        let plain = launch.tag(&Command::new("git"));
        assert!(plain.get_args().next().is_none());
        assert!(
            plain
                .get_envs()
                .any(|(k, v)| k == NONCE_ENV && v == Some(nonce.as_ref()))
        );
        // Recorded before it starts; a launch that never starts leaves no record.
        let records = launcher.records().unwrap();
        assert_eq!(records.live().unwrap(), 1);
        drop(launch);
        assert_eq!(records.live().unwrap(), 0);
        assert!(records.dead().unwrap().is_empty());
        let unrecorded = Launcher::unrecorded().start("git", &[], &[]).unwrap();
        assert_eq!(unrecorded.nonce(), None);
        assert!(
            unrecorded
                .tag(&Command::new("git"))
                .get_envs()
                .next()
                .is_none()
        );
    }

    const SLICE: &str = "app-hgl_ai_builder_test_1.slice";

    /// A record that a dead builder left for a session that `leader` led.
    fn left(dir: &Path, nonce: &str, sid: u32, leader: Option<u64>) -> PathBuf {
        left_in(dir, nonce, sid, leader, "place", crate::procs::boot_id())
    }

    fn left_in(
        dir: &Path,
        nonce: &str,
        sid: u32,
        leader: Option<u64>,
        place: &str,
        boot: Option<String>,
    ) -> PathBuf {
        let records = Records::new(dir.join("records"));
        let container = Container::Session {
            sid: Some(sid),
            leader,
        };
        let root = dir.join(place).join("build");
        std::fs::create_dir_all(&root).unwrap();
        let record = Record {
            nonce: nonce.into(),
            what: "step".into(),
            owner: 1,
            container,
            roots: vec![root.display().to_string()],
            boot,
            slice: Some(SLICE.into()),
        };
        drop(records.create(record).unwrap());
        dir.join(format!("records/{nonce}.json"))
    }

    /// The kernel's view, in which the slice has processes (`1`) or none (`0`).
    fn populated(dir: &Path, processes: &str) {
        let root = dir.join("cgroup");
        let slice = root.join("user.slice").join(SLICE);
        std::fs::create_dir_all(slice.join("run-1.scope")).unwrap();
        std::fs::write(root.join("cgroup.controllers"), "").unwrap();
        let events = format!("populated {processes}\nfrozen 0\n");
        std::fs::write(slice.join("cgroup.events"), events).unwrap();
    }

    /// Both kinds of host: Linux, with an empty slice at first, and macOS.
    fn launchers(dir: &Path) -> [Launcher; 2] {
        populated(dir, "0");
        [Some(dir.join("cgroup")), None]
            .map(|cgroups| Launcher::with_cgroups(dir.join("records"), cgroups))
    }

    const RESULT: &str = "{\"cap\":\"result\",\"status\":143,\"command_status\":143,\
        \"method\":\"scope\",\"memory_limit\":false,\"time_limit\":false,\"stopped\":true}\n";

    /// hgl-ai#3007: that cap is gone, or that the nonce finds nothing, is no proof.
    #[test]
    fn a_former_command_keeps_its_checkout_until_cap_says_that_it_ended() {
        for kind in 0..2 {
            let dir = tempfile::tempdir().unwrap();
            let place = |name: &str| dir.path().join(name).display().to_string();
            // cap died with the builder: no process has this id and token.
            let nonce = new_nonce().unwrap();
            let record = left(dir.path(), &nonce, std::process::id(), Some(1));
            let out = record.with_extension("out");
            let launcher = &launchers(dir.path())[kind];
            let survey = launcher.take_over().unwrap();
            assert_eq!((survey.dead, survey.live, survey.killed), (1, 0, 0));
            assert!(record.is_file() && launcher.unsettled());
            let why = launcher.settle(Some(&place("place"))).unwrap_err();
            assert!(why.to_string().contains(record.to_str().unwrap()), "{why}");
            assert!(launcher.settle(None).is_err());
            launcher.settle(Some(&place("other"))).unwrap();
            // A new checkout can be anywhere but in the ones that are known.
            launcher.settle_outside(&[place("place")]).unwrap();
            assert!(launcher.settle_outside(&[place("other")]).is_err());
            // The next start finds it again.
            let next = &launchers(dir.path())[kind];
            assert_eq!(next.take_over().unwrap().dead, 0, "one builder holds it");
            // Killed in its grace, cap says something and gives no result.
            for text in ["{\"cap\":\"warning\"}\n", &RESULT[..RESULT.len() - 1]] {
                std::fs::write(&out, text).unwrap();
                assert!(launcher.settle(Some(&place("place"))).is_err(), "{text}");
            }
            std::fs::write(&out, format!("{{\"cap\":\"warning\"}}\n{RESULT}")).unwrap();
            launcher.settle(Some(&place("place"))).unwrap();
            assert!(!launcher.unsettled());
            let left = std::fs::read_dir(dir.path().join("records")).unwrap();
            assert_eq!(left.count(), 0);
        }
    }

    /// hgl-ai#3219: the second caller listed the record before the first one removed it.
    #[test]
    fn a_record_that_another_caller_has_settled_is_gone() {
        for kind in 0..2 {
            let dir = tempfile::tempdir().unwrap();
            let nonce = new_nonce().unwrap();
            let record = left(dir.path(), &nonce, std::process::id(), Some(1));
            let launcher = &launchers(dir.path())[kind];
            launcher.take_over().unwrap();
            let (recorder, listed) = launcher.kept(&nonce).unwrap();
            assert!(!recorder.settled(&listed).unwrap());
            std::fs::write(record.with_extension("out"), RESULT).unwrap();
            launcher.settle(None).unwrap();
            assert!(!record.exists());
            assert!(recorder.settled(&listed).unwrap());
        }
    }

    /// hgl-ai#3219: the builder died after it had recorded the gate and before it opened it.
    #[test]
    fn a_gate_that_closed_frees_the_checkout() {
        for (said, freed) in [
            ("hgl-ai-gate: closed\n", true),
            ("hgl-ai-gate: closed", false),
            ("hgl-ai-gate: closed\nmore\n", false),
            ("hgl-ai-gate: waiting\nhgl-ai-gate: closed\n", true),
            // It was ended before it had a word to act on.
            ("hgl-ai-gate: waiting\n", true),
            ("hgl-ai-gate: waiting\nhgl-ai-gate: open\n", false),
            // An older builder did not say that its gate waits.
            ("", false),
        ] {
            for kind in 0..2 {
                let dir = tempfile::tempdir().unwrap();
                let nonce = new_nonce().unwrap();
                let record = left(dir.path(), &nonce, std::process::id(), Some(1));
                std::fs::write(record.with_extension("out"), said).unwrap();
                let launcher = &launchers(dir.path())[kind];
                launcher.take_over().unwrap();
                assert_eq!(launcher.settle(None).is_ok(), freed, "{said:?}");
                assert_eq!(record.exists(), !freed);
            }
        }
    }

    #[test]
    fn what_cap_says_begins_after_the_words_of_its_gate() {
        let open = "hgl-ai-gate: waiting\nhgl-ai-gate: open\n";
        for before in [open, ""] {
            let said = format!("{before}{RESULT}");
            let (gate, mut report) = past_gate(said.as_bytes()).unwrap();
            let mut rest = String::new();
            io::Read::read_to_string(&mut report, &mut rest).unwrap();
            assert!(matches!(gate, Gate::Open) && rest == RESULT, "{rest}");
        }
    }

    /// hgl-ai#3219: cap was killed after its result, and the kernel still shows a process.
    #[test]
    fn a_signalled_cap_with_a_result_needs_an_empty_slice() {
        for (processes, freed) in [("1", false), ("0", true)] {
            let dir = tempfile::tempdir().unwrap();
            let [launcher, _] = launchers(dir.path());
            populated(dir.path(), processes);
            let recorder = launcher.recorder.as_ref().unwrap();
            let nonce = new_nonce().unwrap();
            let place = dir.path().join("place");
            std::fs::create_dir_all(&place).unwrap();
            let record = Record {
                nonce: nonce.clone(),
                what: "step".into(),
                owner: std::process::id(),
                container: Container::Session {
                    sid: Some(std::process::id()),
                    leader: Some(1),
                },
                roots: vec![place.display().to_string()],
                boot: crate::procs::boot_id(),
                slice: Some(SLICE.into()),
            };
            let held = recorder.records.create(record).unwrap();
            let out = dir.path().join(format!("records/{nonce}.out"));
            std::fs::write(out, RESULT).unwrap();
            recorder.release(held, false);
            assert_eq!(!launcher.unsettled(), freed);
            populated(dir.path(), "0");
            launcher.settle(None).unwrap();
        }
    }

    /// hgl-ai#3219: also a cap that ends by itself can leave its command.
    #[test]
    fn only_a_word_of_cap_shows_that_its_command_has_ended() {
        use std::os::unix::process::ExitStatusExt as _;
        let still = "hgl-ai cap: a process is still there after KILL\n";
        let exit = |code: i32| code << 8;
        for (status, said, ended) in [
            (exit(143), RESULT, true),
            (exit(1), still, false),
            (exit(101), "panicked\n", false),
            (exit(0), "", false),
            (exit(2), "hgl-ai cap: invalid arguments\n", true),
            (exit(125), "hgl-ai cap: the command did not run\n", true),
            (exit(126), "hgl-ai cap: permission denied\n", true),
            (exit(127), "hgl-ai cap: command not found\n", true),
            // Its handlers can be gone before it says that a process is left.
            (libc::SIGTERM, "", false),
            (libc::SIGTERM, still, false),
            // The slice must be looked at too.
            (libc::SIGKILL, RESULT, false),
            (libc::SIGKILL, "", false),
        ] {
            let reply = cap_output(said.as_bytes(), io::sink());
            let status = std::process::ExitStatus::from_raw(status);
            assert_eq!(command_ended(status, &reply), ended, "{status}: {said:?}");
        }
    }

    /// hgl-ai#3219: `build shell` runs beside the builder that keeps the record.
    #[test]
    fn a_process_beside_the_builder_sees_what_may_still_write() {
        let dir = tempfile::tempdir().unwrap();
        let place = |name: &str| dir.path().join(name).display().to_string();
        let beside = Launcher::observing(dir.path().join("records"));
        assert!(!beside.unsettled());
        let nonce = new_nonce().unwrap();
        let record = left(dir.path(), &nonce, std::process::id(), Some(1));
        let [builder, _] = launchers(dir.path());
        // With no builder up, then with one that keeps the record.
        for _ in 0..2 {
            assert!(beside.unsettled());
            let why = beside.settle(Some(&place("place"))).unwrap_err();
            assert!(why.to_string().contains(record.to_str().unwrap()), "{why}");
            beside.settle(Some(&place("other"))).unwrap();
            beside.settle_outside(&[place("place")]).unwrap();
            assert!(beside.settle_outside(&[place("other")]).is_err());
            builder.take_over().unwrap();
        }
        // It took nothing from the builder.
        assert!(builder.keeps(&nonce).unwrap() && record.exists());
        builder.set_aside(&nonce).unwrap();
        assert!(!beside.unsettled());
    }

    /// hgl-ai#4390
    #[test]
    fn a_record_that_is_set_aside_holds_nothing_and_any_other_still_does() {
        for kind in 0..2 {
            let dir = tempfile::tempdir().unwrap();
            let place = |name: &str| dir.path().join(name).display().to_string();
            let [a, b] = ["a", "b"].map(|name| {
                let nonce = new_nonce().unwrap();
                let boot = crate::procs::boot_id();
                let record = left_in(dir.path(), &nonce, std::process::id(), Some(1), name, boot);
                (nonce, record)
            });
            let launcher = launchers(dir.path())[kind].clone();
            let launcher = launcher.on_host(Some("host-a".into()));
            launcher.take_over().unwrap();
            let why = launcher.settle(Some(&place("a"))).unwrap_err().to_string();
            let way = format!("`{SETTLE}{} --host host-a --reason TEXT`", a.0);
            assert!(why.contains(&way) && why.contains("make sure"), "{why}");
            assert!(launcher.keeps(&a.0).unwrap());
            launcher.set_aside(&a.0).unwrap();
            assert!(!launcher.keeps(&a.0).unwrap() && !a.1.exists());
            launcher.settle(Some(&place("a"))).unwrap();
            assert!(launcher.settle(Some(&place("b"))).is_err() && b.1.exists());
        }
    }

    /// hgl-ai#3007: on Linux cap can give its result while something still runs, so the
    /// kernel must show that the slice is empty.
    #[test]
    fn a_result_of_cap_frees_a_checkout_only_with_an_empty_slice() {
        let rlimit = RESULT.replace("scope", "rlimit");
        type Change = fn(&Path);
        let cases: [(&str, &str, Change, bool); 7] = [
            ("empty", RESULT, |_| {}, true),
            ("a survivor", RESULT, |dir| populated(dir, "1"), false),
            (
                "no slice",
                RESULT,
                |dir| std::fs::remove_dir_all(dir.join("cgroup/user.slice")).unwrap(),
                true,
            ),
            ("no scope", &rlimit, |_| {}, false),
            (
                "no cgroups",
                RESULT,
                |dir| std::fs::remove_file(dir.join("cgroup/cgroup.controllers")).unwrap(),
                false,
            ),
            (
                "events not readable",
                RESULT,
                |dir| {
                    let events = dir.join("cgroup/user.slice").join(SLICE);
                    let events = events.join("cgroup.events");
                    std::fs::remove_file(&events).unwrap();
                    std::fs::create_dir(&events).unwrap();
                },
                false,
            ),
            (
                "no events",
                RESULT,
                |dir| {
                    let slice = dir.join("cgroup/user.slice").join(SLICE);
                    std::fs::remove_file(slice.join("cgroup.events")).unwrap();
                },
                false,
            ),
        ];
        for (name, result, change, freed) in cases {
            let dir = tempfile::tempdir().unwrap();
            let nonce = new_nonce().unwrap();
            let record = left(dir.path(), &nonce, std::process::id(), Some(1));
            std::fs::write(record.with_extension("out"), result).unwrap();
            let [linux, _] = launchers(dir.path());
            change(dir.path());
            linux.take_over().unwrap();
            assert_eq!(linux.settle(None).is_ok(), freed, "{name}");
            assert_eq!(record.exists(), !freed, "{name}");
            if name == "a survivor" {
                populated(dir.path(), "0");
                linux.settle(None).unwrap();
            }
        }
    }

    #[test]
    fn only_the_empty_slices_of_one_builders_former_starts_are_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("cgroup");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("cgroup.controllers"), "").unwrap();
        for (name, processes) in [("a_1", 0), ("a_2", 1), ("b_1", 0)] {
            let slice = root.join(format!("app.slice/{name}.slice"));
            std::fs::create_dir_all(&slice).unwrap();
            let events = format!("populated {processes}\n");
            std::fs::write(slice.join("cgroup.events"), events).unwrap();
        }
        let empty = container::empty_slices(&root, "a_").unwrap();
        assert_eq!(empty, ["a_1.slice"]);
        let prefix = |dir: &str, outer| slice_prefix(Path::new(dir), outer);
        assert_ne!(prefix("/a", None), prefix("/b", None));
        assert!(prefix("/a", None).starts_with("app-hgl_ai_builder_"));
        // The limits of a turn hold for a builder in it.
        let turn = prefix("/a", Some("app-hgl_ai_turn_1.slice"));
        assert!(turn.starts_with("app-hgl_ai_turn_1-hgl_ai_builder_"));
        // cap would take no such name, so none is recorded.
        let own = |outer: &str| own_slice(Path::new("/a"), Some(outer), "1");
        assert!(own("app-hgl_ai_turn_1.slice").is_some());
        assert_eq!(own("app-a b.slice"), None);
        assert_eq!(own(&format!("{}.slice", "a".repeat(249))), None);
    }

    #[test]
    fn the_weights_of_a_dropped_slice_go_with_those_of_its_builds() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "app-b_1.slice.d",
            "app-b_1-build_0.slice.d",
            "app-b_12.slice.d",
            "app-b_2-build_0.slice.d",
            "app-b_1.slice",
        ] {
            std::fs::create_dir(dir.path().join(name)).unwrap();
        }
        let mut found = weighted(dir.path(), &["app-b_1.slice".into()]);
        found.sort_unstable();
        assert_eq!(found, ["app-b_1-build_0.slice", "app-b_1.slice"]);
        assert!(weighted(&dir.path().join("absent"), &found).is_empty());
    }

    /// A start can set a weight and end before its first scope is there.
    #[test]
    fn a_former_start_that_only_has_settings_is_dropped_too() {
        let dir = tempfile::tempdir().unwrap();
        let (root, settings) = (dir.path().join("cgroup"), dir.path().join("settings"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("cgroup.controllers"), "").unwrap();
        for (name, processes) in [("app-b_1", 0), ("app-b_2", 1)] {
            let slice = root.join(format!("app.slice/{name}.slice"));
            std::fs::create_dir_all(&slice).unwrap();
            let events = format!("populated {processes}\n");
            std::fs::write(slice.join("cgroup.events"), events).unwrap();
        }
        for name in [
            "app-b_1.slice.d",
            "app-b_2-build_0.slice.d",
            "app-b_3-build_0.slice.d",
            "app-b_3-build_1.slice.d",
            "app-b_4.slice.d",
            "app-c_5.slice.d",
        ] {
            std::fs::create_dir_all(settings.join(name)).unwrap();
        }
        let found = former_slices(&root, &settings, "app-b_");
        assert_eq!(found, ["app-b_1.slice", "app-b_3.slice", "app-b_4.slice"]);
        // Without a view of the cgroups nothing is known to be unused.
        std::fs::remove_file(root.join("cgroup.controllers")).unwrap();
        assert!(former_slices(&root, &settings, "app-b_").is_empty());
    }

    /// The record names the slice of the start, and the command runs in its build's.
    #[test]
    fn an_admitted_command_runs_in_the_slice_of_its_build() {
        let dir = tempfile::tempdir().unwrap();
        let launcher = Launcher::recorded(dir.path().into(), Method::Scope);
        let mut launch = launcher.start("step", &[], &[]).unwrap();
        let start = launch.slice().unwrap().to_owned();
        launch.build_slice = Some("app-b_1-build_0.slice".into());
        assert_eq!(launch.slice(), Some("app-b_1-build_0.slice"));
        let (held, _) = launch.recorded.as_ref().unwrap();
        assert_eq!(held.record().slice.as_deref(), Some(start.as_str()));
    }

    /// A cap that the command starts must put its own scope in the same slice.
    #[test]
    fn a_command_in_a_scope_gets_its_slice_with_the_nonce() {
        let dir = tempfile::tempdir().unwrap();
        let start = |method| {
            let launcher = Launcher::recorded(dir.path().into(), method);
            launcher.start("step", &[], &[]).unwrap()
        };
        let (scope, rlimit) = (start(Method::Scope), start(Method::Rlimit));
        let slice = scope.slice().unwrap();
        assert!(
            slice.starts_with(&slice_prefix(dir.path(), outer_slice().as_deref())),
            "{slice}"
        );
        let pair = format!("{SLICE_ENV}={slice}");
        let mut cleared = Command::new("/usr/bin/env");
        cleared.args(["-i", "true"]);
        let tagged = scope.tag(&cleared);
        let args: Vec<_> = tagged.get_args().map(|a| a.to_str().unwrap()).collect();
        let nonce = format!("{NONCE_ENV}={}", scope.nonce().unwrap());
        assert_eq!(args, ["-i", &nonce, &pair, "true"]);
        let has = |cmd: &Command| cmd.get_envs().any(|(k, _)| k == SLICE_ENV);
        assert!(has(&tagged) && has(&scope.tag(&Command::new("true"))));
        assert!(rlimit.slice().is_none() && !has(&rlimit.tag(&cleared)));
    }

    #[test]
    fn a_restart_of_the_host_clears_a_former_command() {
        // The token may be lower or higher than this process's: it proves nothing.
        for leader in [1, u64::MAX] {
            let dir = tempfile::tempdir().unwrap();
            let (nonce, sid) = (new_nonce().unwrap(), std::process::id());
            let boot = Some("before".into());
            let record = left_in(dir.path(), &nonce, sid, Some(leader), "place", boot);
            let [launcher, _] = launchers(dir.path());
            launcher.take_over().unwrap();
            launcher.settle(None).unwrap();
            assert!(!record.exists());
        }
        assert_eq!(crate::procs::boot_id(), crate::procs::boot_id());
        assert!(crate::procs::boot_id().is_some());
    }

    /// A record from before the boot id was written, or one that cannot be read, does not
    /// say when it ran. Its first successor notes the start of the host.
    #[test]
    fn a_restart_of_the_host_clears_a_record_that_names_no_start() {
        for readable in [true, false] {
            for kind in 0..2 {
                let dir = tempfile::tempdir().unwrap();
                let (nonce, sid) = (new_nonce().unwrap(), std::process::id());
                let record = left_in(dir.path(), &nonce, sid, Some(1), "place", None);
                if !readable {
                    std::fs::write(&record, "torn").unwrap();
                }
                let seen = record.with_extension("boot");
                // Another builder start is no restart of the host.
                for _ in 0..2 {
                    let launcher = &launchers(dir.path())[kind];
                    launcher.take_over().unwrap();
                    assert!(launcher.settle(None).is_err());
                    let noted = std::fs::read_to_string(&seen).unwrap();
                    assert_eq!(Some(noted), crate::procs::boot_id());
                }
                std::fs::write(&seen, "before").unwrap();
                let launcher = &launchers(dir.path())[kind];
                launcher.take_over().unwrap();
                launcher.settle(None).unwrap();
                let left = std::fs::read_dir(dir.path().join("records")).unwrap();
                assert_eq!(left.count(), 0);
            }
        }
    }

    /// Its roots are unknown, so it keeps every checkout. A process that dies leaves no
    /// file without data, but a host that goes down can.
    #[test]
    fn an_unreadable_record_keeps_everything_unless_the_host_went_down() {
        for (text, cleared) in [("torn", false), ("", true), ("\0\0", true)] {
            for kind in 0..2 {
                let dir = tempfile::tempdir().unwrap();
                let nonce = new_nonce().unwrap();
                let record = left(dir.path(), &nonce, std::process::id(), Some(1));
                std::fs::write(&record, text).unwrap();
                let launcher = &launchers(dir.path())[kind];
                assert_eq!(launcher.take_over().unwrap().unproven, [None]);
                let any = launcher.settle(Some("/any/place"));
                assert_eq!(any.is_ok(), cleared, "{text:?}");
                assert_eq!(launcher.settle_outside(&["/".into()]).is_ok(), cleared);
                assert_eq!(record.exists(), !cleared);
            }
        }
    }

    /// A record that cannot be removed, and those after it, stay in the fence.
    #[test]
    fn a_record_that_cannot_be_removed_stays_with_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let place = |name: &str| dir.path().join(name).display().to_string();
        let mut records = Vec::new();
        for name in ["a", "b"] {
            let nonce = new_nonce().unwrap();
            let own = Some(1);
            let boot = crate::procs::boot_id();
            let record = left_in(dir.path(), &nonce, std::process::id(), own, name, boot);
            records.push(record);
        }
        let [launcher, _] = launchers(dir.path());
        launcher.take_over().unwrap();
        for record in &records {
            std::fs::write(record.with_extension("out"), RESULT).unwrap();
            // A directory is not removed as a file.
            std::fs::remove_file(record).unwrap();
            std::fs::create_dir(record).unwrap();
        }
        assert!(launcher.settle(None).is_err());
        assert!(launcher.settle(Some(&place("a"))).is_err());
        assert!(launcher.settle(Some(&place("b"))).is_err());
        std::fs::remove_dir(&records[1]).unwrap();
        launcher.settle(Some(&place("b"))).unwrap();
        assert!(launcher.settle(Some(&place("a"))).is_err());
    }

    /// hgl-ai#8919: a record whose roots are all gone, with no process of its session and
    /// none with its mark, is settled by the builder itself.
    #[test]
    fn a_record_whose_roots_are_all_gone_is_settled_by_the_builder_itself() {
        let write_session = |records: &Records, leader: u64, roots: Vec<String>| -> String {
            let nonce = new_nonce().unwrap();
            drop(
                records
                    .create(Record {
                        nonce: nonce.clone(),
                        what: "step".into(),
                        owner: 1,
                        container: Container::Session {
                            sid: Some(std::process::id()),
                            leader: Some(leader),
                        },
                        roots,
                        boot: crate::procs::boot_id(),
                        slice: Some(SLICE.into()),
                    })
                    .unwrap(),
            );
            nonce
        };

        for kind in 0..2 {
            let dir = tempfile::tempdir().unwrap();
            let first_root = dir.path().join("place/build");
            let second_root = dir.path().join("place/scratch");
            std::fs::create_dir_all(&first_root).unwrap();
            std::fs::create_dir_all(&second_root).unwrap();
            let records = Records::new(dir.path().join("records"));
            let nonce = write_session(
                &records,
                1,
                vec![
                    first_root.display().to_string(),
                    second_root.display().to_string(),
                ],
            );
            let record_path = dir.path().join(format!("records/{nonce}.json"));
            let launcher = &launchers(dir.path())[kind];
            launcher.take_over().unwrap();
            assert!(launcher.unsettled() && record_path.exists());

            // Removing only one of the two roots keeps the record.
            std::fs::remove_dir_all(&first_root).unwrap();
            assert!(launcher.settle(None).is_err() && record_path.exists());

            // Removing the last root settles it automatically.
            std::fs::remove_dir_all(&second_root).unwrap();
            launcher.settle(None).unwrap();
            assert!(!launcher.unsettled() && !record_path.exists());
        }

        // After an exchange (take_over) when the roots are already gone, it settles at once.
        let dir = tempfile::tempdir().unwrap();
        let gone_root = dir.path().join("gone/build");
        let records = Records::new(dir.path().join("records"));
        let nonce = write_session(&records, 1, vec![gone_root.display().to_string()]);
        let beside = Launcher::observing(dir.path().join("records"));
        assert!(!beside.unsettled());
        let [next, _] = launchers(dir.path());
        next.take_over().unwrap();
        assert!(!next.unsettled());
        assert!(!dir.path().join(format!("records/{nonce}.json")).exists());

        // While the recorded leader still lives, missing roots do not settle it.
        let live_token = crate::procs::Process::open(std::process::id())
            .unwrap()
            .start_token()
            .unwrap();
        let live_nonce = write_session(&records, live_token, vec![gone_root.display().to_string()]);
        let live_record = dir.path().join(format!("records/{live_nonce}.json"));
        let [launcher, _] = launchers(dir.path());
        let listed = records.dead().unwrap().pop().unwrap();
        assert!(!listed.roots_gone());
        drop(listed);
        let _ = launcher;
        assert!(live_record.exists());
    }

    #[test]
    fn refused_record_extracts_nonce_command_and_path() {
        let nonce = "5e2cbc7332a284e3877b20187e715733";
        let command = format!("{SETTLE}{nonce} --host host-a --reason TEXT");
        let reason = format!(
            "the checkout is not free: a former command may still write there. First make sure \
             that it is gone, then `{command}` (record /var/lib/builder/records/{nonce}.json; a \
             restart of the host clears it too)"
        );
        let (found_nonce, found_cmd, found_path) = refused_record(&reason).unwrap();
        assert_eq!(found_nonce, nonce);
        assert_eq!(found_cmd, command);
        assert_eq!(
            found_path.as_deref(),
            Some("/var/lib/builder/records/5e2cbc7332a284e3877b20187e715733.json")
        );
        // Truncation before the closing `;`/`)` drops the partial path while keeping the command.
        let truncated_path = format!(
            "the checkout is not free: a former command may still write there. First make sure \
             that it is gone, then `{command}` (record /var/lib/builder/rec…"
        );
        assert_eq!(
            refused_record(&truncated_path),
            Some((nonce.into(), command.clone(), None))
        );
        // Truncation inside the command (no closing backtick) is ignored.
        let truncated_cmd =
            format!("the checkout is not free: then `{SETTLE}{nonce} --host host-a --rea…");
        assert!(refused_record(&truncated_cmd).is_none());
        assert!(refused_record("unrelated failure").is_none());
    }

    #[cfg(all(feature = "integration", target_os = "linux"))]
    fn in_own_session(cmd: &mut Command) -> &mut Command {
        use std::os::unix::process::CommandExt as _;
        // SAFETY: setsid is async-signal-safe and has no arguments.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            })
        }
    }

    /// A FIFO, and this process's hold on it: a reader waits until the hold is gone, also
    /// if the test fails.
    #[cfg(feature = "integration")]
    fn fifo(dir: &Path, name: &str) -> (String, std::fs::File) {
        let path = dir.join(name);
        let made = Command::new("mkfifo").arg(&path).status().unwrap();
        assert!(made.success());
        let held = std::fs::File::options().read(true).write(true).open(&path);
        (path.display().to_string(), held.unwrap())
    }

    #[cfg(all(feature = "integration", target_os = "linux"))]
    fn says_up(child: &mut std::process::Child, stderr: &Path) {
        let mut text = [0; 3];
        let stdout = child.stdout.as_mut().unwrap();
        if let Err(e) = io::Read::read_exact(stdout, &mut text) {
            // A child that is ending keeps its own status; one that only closed its
            // output ends here.
            let _ = child.kill();
            let status = child.wait().unwrap();
            let said = std::fs::read(stderr).unwrap_or_default();
            let said = String::from_utf8_lossy(&said);
            panic!("no `up` ({e}): {status}, stderr: {}", said.trim());
        }
        assert_eq!(&text, b"up\n");
    }
}
