use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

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
                let cap = std::env::var_os("HGL_AI_CAP").unwrap_or_else(|| "cap".into());
                let out = probe(cap).output();
                if let Ok(out) = out
                    && out.status.success()
                    && let Ok(CapReply::Result(r)) =
                        cap_output(out.stderr.as_slice(), Box::new(io::sink()))
                    && r.method.as_deref() == Some("scope")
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
    let mut cap = Command::new(program);
    cap.args(["1G", "--time", "10s", "--profile", Profile::Build.name()])
        .args(["--", "/usr/bin/true"])
        .stdin(Stdio::null());
    mark_pooled(&mut cap, true);
    cap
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
    recorded: Option<(Held, Arc<Recorder>)>,
    /// The gate was opened, so cap may have started the command.
    released: bool,
    roots: Vec<PathBuf>,
    readable: Vec<PathBuf>,
    profile: Profile,
    // Where Git's configuration is read from, if not the command's directory.
    config_dir: Option<PathBuf>,
    diagnostics: Option<PathBuf>,
    pub(super) registration: Option<crate::driver::SliceRegistration>,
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
            if pick(&dead) && !dead.past() && !dead.finished(cgroups).unwrap_or(false) {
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
            recorded,
            released: false,
            roots: roots.iter().map(|p| p.to_path_buf()).collect(),
            readable: readable.iter().map(|p| p.to_path_buf()).collect(),
            config_dir: None,
            diagnostics: None,
            registration: None,
            places: self.recorder.as_ref().and_then(|r| {
                let cgroups = r.cgroups.clone()?;
                Some((cgroups, r.records.dir().to_owned()))
            }),
            profile: match what {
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

impl Recorder {
    fn settle(&self, host: &str, pick: impl Fn(&Dead) -> bool) -> io::Result<()> {
        let r = self;
        // They stay listed meanwhile: a second caller must not read an empty list.
        let mut found = r.kept().clone();
        found.retain(|dead| pick(dead));
        let mut unproven = None;
        for dead in &found {
            if r.cgroups.is_some() && !dead.past() {
                container::kill_carriers(dead.nonce());
            }
            if !r.settled(dead)? {
                unproven.get_or_insert(dead);
            }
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
        let finished = || {
            dead.finished(self.cgroups.as_deref())
                .unwrap_or_else(|error| {
                    tracing::warn!(%error, "cannot see whether a former command has ended");
                    false
                })
        };
        let carried =
            || self.cgroups.is_some() && !container::nonce_carriers(dead.nonce()).is_empty();
        let gone = dead.past() || finished() && !carried();
        if gone {
            self.remove(dead)?;
        } else {
            tracing::warn!(record = %dead.path().display(), "a command whose cap is gone may still run");
        }
        Ok(gone)
    }

    /// Have the user manager forget the slices of former starts that are empty. Each start
    /// has its own, and an empty one stays until it is stopped.
    fn drop_slices(&self) {
        let (Some(root), Some(own)) = (&self.cgroups, &self.slice) else {
            return;
        };
        let names = container::empty_slices(
            root,
            &slice_prefix(self.records.dir(), outer_slice().as_deref()),
        );
        let mut names = names.unwrap_or_default();
        names.retain(|name| name != own);
        if !names.is_empty() {
            (self.stop_slices)(&names);
        }
    }

    /// The cap of `held` is gone. Unless its command has `ended` too, the record is one of
    /// a former holder: without the proof that those need, it fences its roots, now and
    /// after a restart.
    fn release(&self, held: Held, ended: bool) {
        if ended {
            let _ = held.remove();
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
    pub fn nonce(&self) -> Option<&str> {
        self.recorded
            .as_ref()
            .map(|(h, _)| h.record().nonce.as_str())
    }

    fn slice(&self) -> Option<&str> {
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
        self.piped(cmd, spec, log, cancel, u64::MAX)
    }

    /// [`Launch::run`] for a child that must not hold the supervisor's log (hgl-ai#559
    /// A5): its stdout and stderr are the write ends of one pipe, and a supervisor thread
    /// copies at most 64 MiB of it into `log`. The child never has a descriptor of the
    /// log file, which it could seek, truncate or keep after the build. The copier has
    /// ended and released `log` before this returns, even if a descendant holds the pipe.
    pub fn run_piped(self, cmd: &Command, spec: CapSpec, log: &Path, cancel: &Cancel) -> StepRun {
        self.piped(cmd, spec, log, cancel, PIPED_LOG_BYTES)
    }

    /// The log keeps at most `most` bytes. A log that cannot be written is an error.
    fn piped(
        self,
        cmd: &Command,
        spec: CapSpec,
        log: &Path,
        cancel: &Cancel,
        most: u64,
    ) -> StepRun {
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
                r.error = Some(format!("a pipe for the output: {e}"));
                return r;
            }
        };
        if let Err(e) = rustix::fs::fcntl_setfl(&reader, rustix::fs::OFlags::NONBLOCK) {
            r.error = Some(format!("a pipe for the output: {e}"));
            return r;
        }
        let err = match writer.try_clone() {
            Ok(w) => w,
            Err(e) => {
                r.error = Some(format!("a pipe for the output: {e}"));
                return r;
            }
        };
        let finish = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let copier = {
            let finish = finish.clone();
            std::thread::spawn(move || copy_output(&mut reader, &mut file, most, &finish))
        };
        // The command, and with it this process's copies of the write end, is consumed
        // by the spawn.
        let mut r = self.capped(cmd, spec, writer.into(), Box::new(err), cancel, r);
        finish.store(true, std::sync::atomic::Ordering::Release);
        copier.thread().unpark();
        let copied = copier
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("the copy of the output panicked")));
        if let Err(e) = copied
            && r.error.is_none()
        {
            r.error = Some(format!("the log is not whole: {}: {e}", log.display()));
        }
        r
    }

    /// What `cap` is told before `--`: the memory, the times and the writable and readable paths.
    fn cap_options(&self, spec: &CapSpec) -> Vec<std::ffi::OsString> {
        let mut options: Vec<std::ffi::OsString> = vec![
            format!("{}B", spec.mem_bytes).into(),
            "--profile".into(),
            self.profile.name().into(),
        ];
        if let Some(time) = spec.time {
            options.push("--time".into());
            options.push(format!("{}s", time.as_secs().max(1)).into());
        }
        options.push("--kill-after".into());
        options.push(format!("{}s", spec.kill_after.as_secs()).into());
        if !spec.address_limit {
            options.push("--no-address-limit".into());
        }
        for root in &self.roots {
            options.push("--writable".into());
            options.push(root.into());
        }
        for root in &self.readable {
            options.push("--readable".into());
            options.push(root.into());
        }
        options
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
        use std::os::unix::process::CommandExt;
        #[cfg(all(test, feature = "integration"))]
        let mut command = Command::new(
            std::path::Path::new("tests/support/cap")
                .canonicalize()
                .unwrap(),
        );
        #[cfg(not(all(test, feature = "integration")))]
        let mut command =
            Command::new(std::env::var_os("HGL_AI_CAP").unwrap_or_else(|| "cap".into()));
        command.args(self.cap_options(&spec));
        mark_pooled(&mut command, spec.pooled);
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
        let mut gated = gate(&self.tag(&command));
        gated.stdin(Stdio::piped()).stdout(stdout);
        // SAFETY: setsid is async signal safe and has no arguments.
        unsafe {
            gated.pre_exec(|| {
                if libc::setsid() < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        let mut cpu = None;
        let started = Instant::now();
        let result = (|| -> io::Result<()> {
            use std::io::Seek as _;
            let mut report = match &self.recorded {
                Some((held, _)) => held.cap_report()?,
                None => tempfile::tempfile()?,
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
                *pid.lock().unwrap() = None;
                drop(child.stdin.take());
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

    pub fn capture(self, cmd: &Command) -> io::Result<Output> {
        if self.recorded.is_none() {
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
        let (tmp, cmd) = self.configure_git(cmd, fetch || names(&["submodule"]))?;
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
#[derive(serde::Deserialize)]
struct Outcome {
    started: Option<bool>,
    method: Option<String>,
    local_oom: Option<bool>,
    oom_kills: Option<u64>,
    status: i32,
    command_status: i32,
    memory_limit: bool,
    time_limit: bool,
    stopped: bool,
    peak_bytes: Option<u64>,
}
enum CapReply {
    Result(Outcome),
    Error(String),
}
pub(super) fn remote_reply(r: &mut StepRun, status: i32, bytes: &[u8]) -> io::Result<()> {
    r.exit = None;
    apply_reply(r, status, cap_output(bytes, Box::new(io::sink()))?)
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
    if outcome.started == Some(false) {
        r.launched = None;
        r.error = Some("cap could not start command".into());
        return Ok(());
    }
    if outcome.method.as_deref() == Some("scope")
        && outcome.oom_kills.unwrap_or(0) > 0
        && outcome.local_oom == Some(false)
    {
        r.error = Some(crate::build::HOST_OOM.into());
        return Ok(());
    }
    if status != outcome.status
        || (!(outcome.memory_limit || outcome.time_limit || outcome.stopped)
            && status != outcome.command_status)
        || ((outcome.memory_limit || outcome.time_limit || outcome.stopped)
            && !matches!(status, 137 | 143))
    {
        return Err(io::Error::other("cap status mismatch"));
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
    match cap_output(report, Box::new(io::sink())) {
        Ok(CapReply::Result(outcome)) => Some(outcome.method.as_deref() == Some("scope")),
        _ => None,
    }
}

fn cap_output(mut reader: impl io::Read, mut dest: Box<dyn io::Write>) -> io::Result<CapReply> {
    use std::io::Write;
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
                if !long_line
                    && let Ok(value) = serde_json::from_slice::<serde_json::Value>(&line)
                    && value["cap"] == "result"
                {
                    result = serde_json::from_value(value).ok();
                    invalid |= result.is_none();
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

    /// Git reads back every entry as it was, those of an included file too.
    #[cfg(feature = "integration")]
    #[test]
    fn git_reads_the_written_configuration_as_the_accounts_own() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let (home, copy) = (dir.path().join("home"), dir.path().join("copy"));
        std::fs::write(
            &home,
            "[include]\n path = more\n[user]\n name = \" A \\\"b\\\" ; # \\\\ \\t\\n\"\n flag\n empty =\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("more"),
            "[url \"https://forge.test/a \\\"b\\\\\"]\n insteadOf = x:\n insteadOf = y:\n",
        )
        .unwrap();
        let mut cmd = Command::new("git");
        cmd.env("GIT_CONFIG_GLOBAL", &home)
            .env("GIT_CONFIG_NOSYSTEM", "1");
        write_git_config(&cmd, None, &copy, true).unwrap();
        let mode = copy.metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let list = |file: &Path| {
            let out = Command::new("git")
                .args(["config", "--includes", "--null", "--list", "--file"])
                .arg(file)
                .output()
                .unwrap();
            assert!(out.status.success());
            let mut entries: Vec<_> = out.stdout.split(|b| *b == 0).map(<[u8]>::to_vec).collect();
            entries.retain(|e| !e.starts_with(b"include."));
            entries
        };
        assert_eq!(list(&copy), list(&home));
        assert_eq!(list(&copy).len(), 6);
        std::fs::write(&home, "[broken").unwrap();
        assert!(write_git_config(&cmd, None, &dir.path().join("none"), true).is_err());
    }

    /// An include that depends on the repository holds for a command run there, and the
    /// repository's own settings stay out of the copy.
    #[cfg(feature = "integration")]
    #[test]
    fn conditional_includes_are_resolved_for_the_commands_repository() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let [repo, other, home] = ["repo", "other", "home"].map(|name| root.join(name));
        for (dir, branch) in [(&repo, "topic"), (&other, "main")] {
            let init = ["init", "--quiet", "--template=", "--initial-branch", branch];
            let out = Command::new("git").args(init).arg(dir).output().unwrap();
            assert!(out.status.success(), "{out:?}");
        }
        let own = "[demo]\n own = 1\n[include]\n path = ../../more\n";
        std::fs::write(repo.join(".git/config"), own).unwrap();
        std::fs::write(root.join("more"), "[demo]\n more = 1\n").unwrap();
        std::fs::write(
            &home,
            format!(
                "[includeIf \"gitdir:{}/\"]\n path = place\n\
                 [includeIf \"onbranch:topic\"]\n path = branch\n",
                repo.display()
            ),
        )
        .unwrap();
        for (name, key) in [("place", "http"), ("branch", "safe")] {
            std::fs::write(root.join(name), format!("[{key}]\n {name} = 1\n")).unwrap();
        }
        let safe = "[safe]\n\tbranch = \"1\"\n";
        let all = format!("[http]\n\tplace = \"1\"\n{safe}");
        for (cwd, network, want) in [
            (&repo, true, all.as_str()),
            (&repo, false, safe),
            (&other, true, ""),
        ] {
            let mut cmd = Command::new("git");
            cmd.env("GIT_CONFIG_GLOBAL", &home)
                .env("GIT_CONFIG_NOSYSTEM", "1");
            let copy = tempfile::tempdir_in(&root).unwrap();
            let copy = copy.path().join("copy");
            write_git_config(&cmd, Some(cwd), &copy, network).unwrap();
            assert_eq!(std::fs::read_to_string(copy).unwrap(), want, "{cwd:?}");
        }
    }

    #[test]
    fn launch_failures_and_host_oom_are_not_build_failures() {
        let mut run = StepRun::default();
        let line = b"hgl-ai cap: cannot start\n";
        apply_reply(
            &mut run,
            126,
            cap_output(&line[..], Box::new(io::sink())).unwrap(),
        )
        .unwrap();
        assert!(run.exit.is_none() && run.error.unwrap().contains("cannot start"));
        for (started, local) in [(false, false), (true, false), (true, true)] {
            let data = serde_json::json!({"status":137,"command_status":137,"method":"scope",
                "started":started,"memory_limit":local,"time_limit":false,"stopped":false,
                "oom_kills":1,"local_oom":local});
            let mut run = StepRun::default();
            apply_reply(
                &mut run,
                137,
                CapReply::Result(serde_json::from_value(data).unwrap()),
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

    /// cmd.cap.run.v2: 125 with an error is cap's own, with a result the command's.
    #[tokio::test(start_paused = true)]
    async fn a_cap_that_was_not_admitted_did_not_launch_the_step() {
        let reply = |bytes: &[u8]| {
            let mut run = StepRun {
                launched: Some(tokio::time::Instant::now().into_std()),
                ..StepRun::default()
            };
            let reply = cap_output(bytes, Box::new(io::sink())).unwrap();
            apply_reply(&mut run, 125, reply).unwrap();
            run
        };
        let why = "hgl-ai cap: a cap of 500G never fits this host; the command did not run";
        let run = reply(format!("{why}\n").as_bytes());
        assert!(run.launched.is_none() && run.exit.is_none(), "{run:?}");
        assert_eq!(run.error.as_deref(), Some(why));

        let own = br#"{"cap":"result","status":125,"command_status":125,"method":"scope","memory_limit":false,"time_limit":false,"stopped":false}
"#;
        let run = reply(own);
        assert!(run.launched.is_some() && run.error.is_none(), "{run:?}");
        assert_eq!(run.exit, Some(125));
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
        let cap = probe("cap");
        let marked = cap.get_envs().find(|(k, _)| *k == POOLED_ENV);
        assert_eq!(marked.and_then(|(_, v)| v?.to_str()), Some("1"));
    }

    #[cfg(feature = "integration")]
    #[test]
    fn child_diagnostics_are_separate_from_the_cap_protocol() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let launcher = Launcher::recorded(dir.path().join("records"), Method::Rlimit);
        let mut cmd = Command::new("/usr/bin/env");
        cmd.args([
            "-i",
            "/bin/sh",
            "-c",
            r#"test -n "$HGL_AI_RECORD" || exit 5
printf '%s\n' '{"cap":"result"}' >&2
printf unfinished >&2"#,
        ]);
        let run = launcher.start("step", &[dir.path()], &[]).unwrap().run(
            &cmd,
            CapSpec::new(1 << 30),
            &log,
            &Cancel::default(),
        );
        assert_eq!(run.exit, Some(0), "{run:?}");
        assert!(
            std::fs::read_to_string(log)
                .unwrap()
                .ends_with("unfinished")
        );
    }

    /// hgl-ai#3134
    #[cfg(feature = "integration")]
    #[test]
    fn a_step_counts_no_cpu_time_of_a_step_beside_it() {
        use std::io::{Read as _, Write as _};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // The idle step holds a pipe open from before the busy one starts
        // until after it has ended.
        let fifos = Command::new("mkfifo")
            .args([root.join("begun"), root.join("end")])
            .status();
        assert!(fifos.unwrap().success());
        // Held open both ways, so no open of a pipe waits for the other side.
        let pipe = |name| {
            let mut open = std::fs::File::options();
            open.read(true).write(true).open(root.join(name)).unwrap()
        };
        let (begun, end) = (pipe("begun"), pipe("end"));
        let launcher = Launcher::recorded(root.join("records"), Method::Rlimit);
        let run = |name: &str, body: &str| {
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", body]).current_dir(root);
            let log = root.join(format!("{name}.log"));
            let launch = launcher.start(name, &[root], &[])?;
            Ok::<_, std::io::Error>(launch.run(
                &cmd,
                CapSpec::new(1 << 30),
                &log,
                &Cancel::default(),
            ))
        };
        let (idle, busy) = std::thread::scope(|s| {
            let idle = s.spawn(|| {
                let ran = run("idle", "echo >begun; read -r line <end");
                // Also where it failed before its own line: the read below ends.
                (&begun).write_all(b"\n").unwrap();
                ran
            });
            (&begun).read_exact(&mut [0]).unwrap();
            let busy = run("busy", "i=0; while [ $i -lt 800000 ]; do i=$((i+1)); done");
            (&end).write_all(b"\n").unwrap();
            (idle.join().unwrap(), busy)
        });
        let (idle, busy) = (idle.unwrap(), busy.unwrap());
        for r in [&idle, &busy] {
            assert_eq!(r.exit, Some(0), "{r:?}");
        }
        let (idle, busy) = (idle.cpu.unwrap(), busy.cpu.unwrap());
        assert!(idle < busy / 2, "idle {idle:?}, busy {busy:?}");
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
        ("live.rs", include_str!("../live.rs")),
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

    /// hgl-ai#4609: a macOS step writes a pipe. Its log is still whole, however long; a
    /// process that the step leaves with the pipe open holds up nothing; and a log that
    /// could not be written is an error of a step that passed.
    #[cfg(feature = "integration")]
    #[test]
    fn a_piped_step_has_its_whole_log_and_waits_for_no_descendant() {
        use std::io::{BufRead as _, Write as _};
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("step.log");
        let (never, hold) = fifo(dir.path(), "never");
        let run = |script: &str, log: &Path| {
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", script]);
            let launch = Launcher::unrecorded().start("step", &[], &[]).unwrap();
            launch.run_whole(&cmd, CapSpec::new(1 << 30), log, &Cancel::default())
        };
        let long = PIPED_LOG_BYTES + 5;
        let ran = run(&format!("head -c {long} /dev/zero; echo end"), &log);
        assert_eq!((ran.exit, ran.error), (Some(0), None));
        assert_eq!(std::fs::metadata(&log).unwrap().len(), long + 4);

        for left in [format!("read -r _ < '{never}'"), "yes".into()] {
            let ran = run(
                &format!("({left}) & echo out > /dev/fd/1; echo err >&2"),
                &log,
            );
            assert_eq!((ran.exit, ran.error), (Some(0), None), "{left}");
            let text = std::fs::read_to_string(&log).unwrap();
            assert!(text.contains("out\n") && text.contains("err\n"), "{left}");
        }
        drop(hold);

        // The log is a pipe that loses its reader once the step runs. The tester's sandbox
        // has no /dev/full. The step writes more than a pipe holds, so the write fails even
        // if a process that another test forks has the reader for a moment.
        let ((lost, reader), (up, held), (go, mut release)) = (
            fifo(dir.path(), "lost"),
            fifo(dir.path(), "up"),
            fifo(dir.path(), "go"),
        );
        let script = format!(
            "echo up > '{up}'; read -r _ < '{go}'; head -c {} /dev/zero",
            2 * PIPE_BYTES
        );
        // A reader alone, opened while the hold lets it: the step's thread takes the hold
        // along, so a step that ends before it says `up` ends the read too.
        let mut says = io::BufReader::new(std::fs::File::open(&up).unwrap());
        let (said, ran) = std::thread::scope(|scope| {
            let step = scope.spawn(|| {
                let _held = held;
                run(&script, Path::new(&lost))
            });
            let mut said = String::new();
            says.read_line(&mut said).unwrap();
            drop(reader);
            release.write_all(b"go\n").unwrap();
            (said, step.join().unwrap())
        });
        assert_eq!((&*said, ran.exit), ("up\n", Some(0)), "{:?}", ran.error);
        let why = ran.error.unwrap();
        assert!(
            why.starts_with(&format!("the log is not whole: {lost}: ")),
            "{why}"
        );
    }

    /// hgl-ai#3165: a process that the first command left holds up the cleanup after it,
    /// until a second command has run.
    #[cfg(feature = "integration")]
    #[test]
    fn a_command_ended_before_the_cleanup_after_it() {
        use std::io::{BufRead as _, Write as _};
        let dir = tempfile::tempdir().unwrap();
        let ((up, _up), (told, held), (go, mut release), (never, _never)) = (
            fifo(dir.path(), "up"),
            fifo(dir.path(), "told"),
            fifo(dir.path(), "go"),
            fifo(dir.path(), "never"),
        );
        // It waits for a child that takes no TERM, so only its own TERM wakes it.
        let left = dir.path().join("left");
        let script = format!(
            "trap '' TERM\nread -r _ < '{never}' & kid=$!\n\
             trap \"echo told > '{told}'; read -r _ < '{go}'; kill -9 $kid; exit\" TERM\n\
             echo up > '{up}'\nwait\n"
        );
        std::fs::write(&left, script).unwrap();
        let launcher = Launcher::recorded(dir.path().join("records"), Method::Rlimit);
        let run = |name: &str, script: String| {
            let launch = launcher.start("step", &[dir.path()], &[]).unwrap();
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", &script]);
            let log = dir.path().join(name);
            let run = launch.run(&cmd, CapSpec::new(1 << 30), &log, &Cancel::default());
            assert_eq!((run.exit, &run.error), (Some(0), &None));
            run.ended.unwrap()
        };
        let (first, second) = std::thread::scope(|scope| {
            let step = format!("/bin/sh '{}' & read -r _ < '{up}'", left.display());
            let first = scope.spawn(|| run("first", step));
            let mut line = String::new();
            io::BufReader::new(held).read_line(&mut line).unwrap();
            let second = run("second", "true".into());
            release.write_all(b"go\n").unwrap();
            (first.join().unwrap(), second)
        });
        assert!(first < second, "{first} is not before {second}");
    }

    #[cfg(feature = "integration")]
    #[test]
    fn dropping_a_launch_sweeps_its_recorded_session() {
        use std::os::unix::process::{CommandExt, ExitStatusExt};
        let dir = tempfile::tempdir().unwrap();
        let launcher = Launcher::recorded(dir.path().join("records"), Method::Rlimit);
        let mut launch = launcher.start("step", &[dir.path()], &[]).unwrap();
        let mut command = launch.tag(&Command::new("/bin/cat"));
        command.stdin(Stdio::piped());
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
        let mut child = command.spawn().unwrap();
        let held = &mut launch.recorded.as_mut().unwrap().0;
        held.set_container(Container::Session {
            sid: Some(child.id()),
            leader: Some(leader_token(child.id()).unwrap()),
        })
        .unwrap();
        drop(launch);
        drop(child.stdin.take());
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGTERM));
        assert_eq!(launcher.records().unwrap().live().unwrap(), 0);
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
        let record = Record {
            nonce: nonce.into(),
            what: "step".into(),
            owner: 1,
            container,
            roots: vec![dir.join(place).join("build").display().to_string()],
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

    #[cfg(feature = "integration")]
    #[test]
    fn a_gate_whose_owner_is_gone_says_that_it_closed() {
        let mut echo = Command::new("/bin/echo");
        echo.arg("ran");
        let out = gate(&echo).stdin(Stdio::null()).output().unwrap();
        assert_eq!((out.status.code(), &*out.stdout), (Some(125), &b""[..]));
        let (gate, _) = past_gate(&*out.stderr).unwrap();
        assert!(matches!(gate, Gate::Closed), "{out:?}");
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

    /// hgl-ai#3219: the gate still waits when the takeover ends it, so it cannot say that it
    /// closed.
    #[cfg(all(feature = "integration", target_os = "linux"))]
    #[test]
    fn a_gate_that_a_takeover_ends_frees_the_checkout() {
        use std::os::unix::process::ExitStatusExt as _;
        let dir = tempfile::tempdir().unwrap();
        let nonce = new_nonce().unwrap();
        let out = dir.path().join(format!("records/{nonce}.out"));
        std::fs::create_dir(out.parent().unwrap()).unwrap();
        std::fs::write(&out, WAITING).unwrap();
        let report = std::fs::File::options().append(true).open(&out).unwrap();
        let mut gated = gate(&Command::new("/usr/bin/true"));
        gated.stdin(Stdio::piped()).stderr(report);
        // It holds the gate's stdin open.
        let mut child = in_own_session(&mut gated).spawn().unwrap();
        let token = leader_token(child.id()).unwrap();
        let record = left(dir.path(), &nonce, child.id(), Some(token));
        // While the gate lives it can still open.
        let dead = Records::new(dir.path().join("records")).dead().unwrap();
        assert!(!dead[0].finished(None).unwrap());
        drop(dead);
        let [launcher, _] = launchers(dir.path());
        launcher.take_over().unwrap();
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGTERM));
        assert!(!launcher.unsettled() && !record.exists());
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
            let record = Record {
                nonce: nonce.clone(),
                what: "step".into(),
                owner: std::process::id(),
                container: Container::Session {
                    sid: Some(std::process::id()),
                    leader: Some(1),
                },
                roots: vec![dir.path().join("place").display().to_string()],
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
            let reply = cap_output(said.as_bytes(), Box::new(io::sink()));
            let status = std::process::ExitStatus::from_raw(status);
            assert_eq!(command_ended(status, &reply), ended, "{status}: {said:?}");
        }
    }

    /// hgl-ai#3219: the builder stays up while its cap is killed.
    #[cfg(feature = "integration")]
    #[test]
    fn a_killed_cap_leaves_its_record_and_the_fence() {
        let dir = tempfile::tempdir().unwrap();
        let [place, other] = ["place", "other"].map(|name| dir.path().join(name));
        std::fs::create_dir(&place).unwrap();
        let records = dir.path().join("records");
        let launcher = Launcher::recorded(records.clone(), Method::Rlimit);
        let run = |script: &str| {
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", script]);
            let launch = launcher.start("step", &[&place], &[]).unwrap();
            let log = dir.path().join("log");
            launch.run(&cmd, CapSpec::new(1 << 30), &log, &Cancel::default())
        };
        let kept = launcher.kept_changes().unwrap();
        assert_eq!(run("exit 3").exit, Some(3));
        assert!(!launcher.unsettled() && !kept.has_changed().unwrap());
        // The step's parent is its cap.
        let ran = run("kill -9 $PPID");
        assert!(ran.error.is_some() && ran.exit.is_none(), "{ran:?}");
        assert!(launcher.unsettled() && kept.has_changed().unwrap());
        assert!(launcher.settle(place.to_str()).is_err());
        launcher.settle(other.to_str()).unwrap();
        drop(launcher);
        // So does the next start.
        let next = Launcher::recorded(records, Method::Rlimit);
        assert_eq!(next.take_over().unwrap().dead, 1);
        assert!(next.settle(place.to_str()).is_err());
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

    /// hgl-ai#4390
    #[cfg(all(feature = "integration", target_os = "linux"))]
    #[test]
    fn a_record_whose_command_is_seen_to_run_is_not_set_aside() {
        let dir = tempfile::tempdir().unwrap();
        let nonce = new_nonce().unwrap();
        let record = left(dir.path(), &nonce, std::process::id(), Some(1));
        let [launcher, _] = launchers(dir.path());
        launcher.take_over().unwrap();
        // It ends by itself as its input closes, also if the test fails.
        let mut child = Command::new("cat")
            .env(NONCE_ENV, &nonce)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let why = launcher.set_aside(&nonce).unwrap_err().to_string();
        assert!(why.contains(&format!("process {} ", child.id())), "{why}");
        assert!(record.exists() && launcher.unsettled());
        drop(child.stdin.take());
        child.wait().unwrap();
        launcher.set_aside(&nonce).unwrap();
        assert!(!record.exists() && !launcher.unsettled());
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

    #[cfg(all(feature = "integration", target_os = "linux"))]
    #[test]
    #[should_panic(expected = "exit status: 3, stderr: no scope")]
    fn a_child_that_ends_before_it_is_up_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let errors = dir.path().join("stderr");
        let mut child = Command::new("/bin/sh")
            .args(["-c", "echo no scope >&2; exit 3"])
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(&errors).unwrap())
            .spawn()
            .unwrap();
        says_up(&mut child, &errors);
    }

    /// hgl-ai#3007: another process can have both the pid and the start token of a cap
    /// that ran before the host started again.
    #[cfg(all(feature = "integration", target_os = "linux"))]
    #[test]
    fn a_takeover_signals_no_process_that_may_not_be_the_recorded_one() {
        for boot in [Some("before".to_owned()), None] {
            let dir = tempfile::tempdir().unwrap();
            let errors = dir.path().join("stderr");
            let mut other = in_own_session(Command::new("cat").stdin(Stdio::piped()))
                .stdout(Stdio::piped())
                .stderr(std::fs::File::create(&errors).unwrap())
                .spawn()
                .unwrap();
            // Its answer shows that it is in its own session.
            io::Write::write_all(other.stdin.as_mut().unwrap(), b"up\n").unwrap();
            says_up(&mut other, &errors);
            let token = leader_token(other.id()).unwrap();
            let nonce = new_nonce().unwrap();
            let known = boot.is_some();
            let record = left_in(dir.path(), &nonce, other.id(), Some(token), "p", boot);
            let [launcher, _] = launchers(dir.path());
            assert_eq!(launcher.take_over().unwrap().killed, 0);
            assert_eq!(record.exists(), !known);
            drop(other.stdin.take());
            assert!(other.wait().unwrap().success());
        }
    }

    /// hgl-ai#3008: a helper that may not be read makes the step's reading unknown, also
    /// where no process of the step is its parent.
    #[cfg(all(feature = "integration", target_os = "linux"))]
    #[test]
    fn a_detached_helper_that_cannot_be_read_leaves_no_reading() {
        use crate::driver::admission::{live_rss, monotonic};
        use std::io::Read as _;
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let nonce = new_nonce().unwrap();
        // The kernel hides the environment of a program that its user may not read.
        let helper = dir.path().join("cat");
        // Not copied here: a child that another test forks meanwhile would hold the file open
        // for writing until its `exec`, and the helper could not start (ETXTBSY).
        let copied = Command::new("cp").arg("/bin/cat").arg(&helper).status();
        assert!(copied.unwrap().success());
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o111)).unwrap();
        let (hello, end) = (dir.path().join("hello"), dir.path().join("end"));
        std::fs::write(&hello, "x").unwrap();
        let made = Command::new("mkfifo").arg(&end).status().unwrap();
        assert!(made.success());
        let launched = monotonic();
        // The subshell exits, so the helper loses its parent. It runs until `end` closes.
        let mut step = Command::new("/bin/sh")
            .args(["-c", r#"( "$1" "$2" "$3" & ); exec >&-; read -r _"#, "sh"])
            .args([&helper, &hello, &end])
            .env(NONCE_ENV, &nonce)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut out = step.stdout.take().unwrap();
        out.read_exact(&mut [0]).unwrap();
        let hidden = container::nonce_carriers(&nonce).len() == 1;
        // To a step that started later than all of them, a hidden process is another's.
        let read = |at| live_rss(&[("no nonce", at), (&nonce, at)])[1];
        let readings = (read(launched), read(Duration::MAX));
        drop(std::fs::OpenOptions::new().write(true).open(&end).unwrap());
        out.read_to_end(&mut Vec::new()).unwrap();
        drop(step.stdin.take());
        step.wait().unwrap();
        // Root may read it, and then it counts.
        assert_eq!(readings.0.is_none(), hidden);
        assert!(readings.1.is_some_and(|bytes| bytes > 0));
    }

    /// hgl-ai#3007: cap starts its step in another session, and the step ignores TERM.
    /// What the nonce finds ends. That alone does not free the checkout.
    #[cfg(all(feature = "integration", target_os = "linux"))]
    #[test]
    fn a_takeover_ends_a_step_that_outlives_its_cap() {
        for cap_lives in [true, false] {
            let dir = tempfile::Builder::new().prefix("a b").tempdir().unwrap();
            // Of this run alone: the kill looks at every process of the host.
            let nonce = new_nonce().unwrap();
            let (never, _hold) = fifo(dir.path(), "never");
            let step = r#"trap '' TERM; echo up; read -r _ < "$1""#;
            let errors = dir.path().join("stderr");
            let mut cap = Command::new("/bin/sh");
            // It exits on TERM and leaves the step.
            cap.args([
                "-c",
                r#"trap 'exit 143' TERM; setsid sh -c "$1" step "$2" 2>&- & wait"#,
            ])
            .args(["cap", step, &never])
            .env(NONCE_ENV, &nonce)
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(&errors).unwrap());
            let mut cap = in_own_session(&mut cap).spawn().unwrap();
            let leader = leader_token(cap.id()).unwrap();
            says_up(&mut cap, &errors);
            if !cap_lives {
                cap.kill().unwrap();
                cap.wait().unwrap();
            }
            let record = left(dir.path(), &nonce, cap.id(), Some(leader));
            assert!(!container::nonce_carriers(&nonce).is_empty());
            // hgl-ai#3008: the real read finds the step.
            let resident = crate::driver::admission::live_rss(&[(&nonce, Duration::MAX)])[0];
            assert_eq!(
                resident.is_some_and(|bytes| bytes > 0),
                cfg!(target_os = "linux")
            );
            let [launcher, _] = launchers(dir.path());
            let survey = launcher.take_over().unwrap();
            let left = container::nonce_carriers(&nonce).len();
            container::kill_carriers(&nonce);
            assert_eq!(left, 0, "cap lives: {cap_lives}, {survey:?}");
            assert!(record.exists() && launcher.settle(None).is_err());
            let _ = cap.wait();
        }
    }

    /// hgl-ai#3006: this tree's cap, not the stand-in that takes any name.
    #[cfg(all(feature = "integration", target_os = "linux"))]
    #[test]
    fn real_cap_accepts_every_profile_that_a_launch_can_name() {
        let program = crate::integration::real_cap();
        let dir = tempfile::tempdir().unwrap();
        let ask = |name: &str| {
            Command::new(&program)
                .args(["cap", "1G", "--profile", name, "--writable"])
                .arg(dir.path())
                .args(["--", "/usr/bin/true"])
                .output()
                .unwrap()
        };
        for profile in Profile::ALL {
            let out = ask(profile.name());
            let why = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{}: {why}", profile.name());
        }
        // cap does judge the name: an unknown one is a usage error.
        assert_eq!(ask("unknown").status.code(), Some(2));
    }

    /// hgl-ai#3007: with this tree's cap and the kernel's cgroups. The builder is gone and
    /// the step has left a process with neither its session nor its environment.
    #[cfg(all(feature = "integration", target_os = "linux"))]
    #[test]
    fn real_cap_frees_a_checkout_only_when_its_slice_is_empty() {
        let usable = Command::new("systemd-run")
            .args(["--user", "--scope", "--quiet", "--collect", "--", "true"])
            .env("XDG_RUNTIME_DIR", runtime_dir())
            .output();
        if !usable.is_ok_and(|out| out.status.success()) {
            eprintln!("skipped: systemd-run --user --scope is not available here");
            return;
        }
        let program = crate::integration::real_cap();
        #[derive(Debug, PartialEq)]
        enum Case {
            Ended,
            /// Something else is in the slice, which cap does not end.
            Survivor,
            CapKilled,
        }
        for case in [Case::Ended, Case::Survivor, Case::CapKilled] {
            let dir = tempfile::tempdir().unwrap();
            let place = dir.path().join("place");
            std::fs::create_dir(&place).unwrap();
            let records = dir.path().join("records");
            let (never, hold) = fifo(&place, "never");
            let mut launch = Launcher::recorded(records.clone(), Method::Scope)
                .start("step", &[&place], &[])
                .unwrap();
            let slice = launch.slice().unwrap().to_owned();
            let wait = r#"echo up; read -r _ < "$1""#;
            let mut cap = Command::new(&program);
            cap.args(["cap", "1G", "--profile", "build", "--writable"])
                .arg(&place)
                .args(["--", "/bin/sh", "-c"])
                .arg(r#"trap '' TERM; env -i /usr/bin/setsid /bin/sh -c "$1" wait "$2" & wait"#)
                .args(["step", wait, &never]);
            let mut cap = launch.tag(&cap);
            let (mut held, _) = launch.recorded.take().unwrap();
            cap.stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(held.cap_report().unwrap());
            let mut cap = in_own_session(&mut cap).spawn().unwrap();
            held.set_container(Container::Session {
                sid: Some(cap.id()),
                leader: Some(leader_token(cap.id()).unwrap()),
            })
            .unwrap();
            let record = records.join(format!("{}.json", held.record().nonce));
            // The builder is gone.
            drop((held, launch));
            says_up(&mut cap, &record.with_extension("out"));
            let survivor = (case == Case::Survivor).then(|| {
                let errors = dir.path().join("stderr");
                let mut other = Command::new("systemd-run")
                    .args(["--user", "--scope", "--quiet", "--collect"])
                    .arg(format!("--slice={slice}"))
                    .args(["--", "/bin/sh", "-c", wait, "wait", &never])
                    .env("XDG_RUNTIME_DIR", runtime_dir())
                    .stdout(Stdio::piped())
                    .stderr(std::fs::File::create(&errors).unwrap())
                    .spawn()
                    .unwrap();
                says_up(&mut other, &errors);
                other
            });
            if case == Case::CapKilled {
                cap.kill().unwrap();
                cap.wait().unwrap();
            }
            let empty = || container::slice_is_empty(Path::new(container::CGROUPS), &slice);
            assert!(!empty().unwrap());
            let next = Launcher::recorded(records, Method::Scope);
            next.take_over().unwrap();
            let _ = cap.wait();
            let report = std::fs::File::open(record.with_extension("out"));
            let result = report.ok().and_then(cap_result);
            let finished = case != Case::CapKilled;
            let freed = case == Case::Ended;
            assert_eq!(
                result,
                finished.then_some(true).filter(|_| !freed),
                "{case:?}"
            );
            assert_eq!(empty().unwrap(), freed, "{case:?}");
            assert_eq!(next.settle(None).is_ok(), freed, "{case:?}");
            assert_eq!(record.exists(), !freed, "{case:?}");
            // What is left reads the end of the FIFO, and ends.
            drop(hold);
            if let Some(mut survivor) = survivor {
                assert!(!survivor.wait().unwrap().success());
                assert!(empty().unwrap());
                next.settle(None).unwrap();
            }
            // The slice is this test's own, with all that is still in it.
            let stopped = Command::new("systemctl")
                .args(["--user", "stop", &slice])
                .env("XDG_RUNTIME_DIR", runtime_dir())
                .status();
            assert!(stopped.unwrap().success());
        }
    }
}
