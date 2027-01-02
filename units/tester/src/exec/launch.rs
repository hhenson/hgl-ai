pub mod packed;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::{Duration, Instant};

use crate::cap::{CapSpec, Method};
use crate::container::{self, NONCE_ENV};

use crate::lock::FileLock;

use super::record::{Container, Held, Record, Records};
use super::share::{SLICE_ENV, Share};
use super::{Cancel, StepRun};

impl Method {
    // Probe the actual cap command once. A user bus socket by itself
    // does not mean the service can start scopes.
    pub fn detect() -> Self {
        #[cfg(all(target_os = "linux", not(test)))]
        {
            static METHOD: std::sync::OnceLock<Method> = std::sync::OnceLock::new();
            *METHOD.get_or_init(|| {
                let out = probe().stdin(Stdio::null()).output();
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

/// The cap that [`Method::detect`] runs. It asks the host for no share of its memory, which
/// it does not need: a full host would keep it waiting, outside `--time`, or refuse it
/// (125), and neither says whether scopes work (hgl-ai#5028).
#[cfg(target_os = "linux")]
fn probe() -> Command {
    let mut cap = cap_command(std::env::var_os("HGL_AI_CAP").unwrap_or_else(|| "cap".into()));
    mark_pooled(&mut cap, true);
    cap.args(["1G", "--time", "10s", "--profile", PROFILE])
        .args(["--", "/usr/bin/true"]);
    cap
}

/// Read while a child is between its fork and its exec.
static STARTING: RwLock<()> = RwLock::new(());

/// Start a child of the service. From its fork to its exec a child holds every
/// file the service has open. A program that the service is writing at that
/// moment stays open for writing, and running it fails with "text file busy".
/// `spawn` returns only after the child has let go of those files, so waiting
/// here for the starts in flight means that no program written before this
/// start is still held.
pub(crate) fn start_child(cmd: &mut Command) -> io::Result<Child> {
    let_go_of_writers(cmd);
    drop(STARTING.write().unwrap_or_else(PoisonError::into_inner));
    let _starting = STARTING.read().unwrap_or_else(PoisonError::into_inner);
    cmd.spawn()
}

/// Have the child close the files it inherited open for writing before its exec.
/// The exec closes them too, but Linux can let `spawn` return a moment before
/// that (hgl-ai#3753). Only files that the exec would close are closed.
#[cfg(target_os = "linux")]
fn let_go_of_writers(cmd: &mut Command) {
    use rustix::fs::{FileType, Mode, OFlags, RawDir, fcntl_getfl, fstat, open};
    use rustix::io::{FdFlags, close, fcntl_getfd};
    use std::os::{fd::BorrowedFd, unix::process::CommandExt};
    fn close_writers() -> io::Result<()> {
        let dir = open(
            c"/proc/self/fd",
            OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let mut names = [std::mem::MaybeUninit::uninit(); 4096];
        let mut names = RawDir::new(&dir, &mut names);
        while let Some(entry) = names.next() {
            let entry = entry?;
            let name = entry.file_name().to_str().ok();
            let Some(raw) = name.and_then(|n| n.parse::<i32>().ok()) else {
                continue; // `.` and `..`
            };
            // SAFETY: the directory lists the open descriptors of this process, and its
            // only thread closes each one after its last use here.
            let fd = unsafe { BorrowedFd::borrow_raw(raw) };
            if fcntl_getfd(fd)?.contains(FdFlags::CLOEXEC)
                && fcntl_getfl(fd)?.intersects(OFlags::WRONLY | OFlags::RDWR)
                && FileType::from_raw_mode(fstat(fd)?.st_mode) == FileType::RegularFile
            {
                // SAFETY: as above. The exec that follows would close it.
                unsafe { close(raw) };
            }
        }
        Ok(())
    }
    // SAFETY: only system calls, on the stack: async signal safe.
    unsafe { cmd.pre_exec(close_writers) };
}

#[cfg(not(target_os = "linux"))]
fn let_go_of_writers(_: &mut Command) {}

/// How long a recorded command's leftovers have between TERM and KILL.
/// Tells cap that the pool holds the memory of this step (units/cap, `POOLED_ENV`).
const POOLED_ENV: &str = "HGL_AI_STEP_POOLED";
const GRACE: Duration = Duration::from_secs(5);

use super::diagnostic::stop_diagnostic;
pub(crate) use super::diagnostic::{PIPED_LOG_BYTES, append_stop_reason};

/// Starts a lane's children; see the module documentation.
#[derive(Clone, Default)]
pub struct Launcher {
    #[cfg(all(test, feature = "integration"))]
    pub(crate) before_result: Option<ResultProbe>,
    /// Directories outside the workspace where a test's script marks its attempts.
    #[cfg(all(test, feature = "integration"))]
    pub(crate) marks: Vec<PathBuf>,
    pub(crate) fenced: super::Fence,
    /// Stands for the time between two looks at what another process holds.
    #[cfg(test)]
    pub(crate) pause: Option<Arc<dyn Fn() + Send + Sync>>,
    recorder: Option<Arc<Recorder>>,
    /// What the packed steps start by.
    own: Option<Arc<super::own::Own>>,
    share: Arc<Share>,
    /// Reads the setting `cpu_weight`.
    weight: Option<Arc<dyn Fn() -> u32 + Send + Sync>>,
}

struct Recorder {
    records: Records,
    method: Method,
}

type SignalTarget = Arc<std::sync::Mutex<Option<u32>>>;

struct StepLog<W = std::fs::File> {
    file: W,
    remaining: u64,
    written: u64,
    incomplete: bool,
    last_byte: Option<u8>,
}

impl<W: io::Write> io::Write for StepLog<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let kept = buf.len().min(self.remaining as usize);
        let mut rest = &buf[..kept];
        while !rest.is_empty() {
            match self.file.write(rest) {
                Ok(0) => {
                    self.incomplete = true;
                    break;
                }
                Ok(n) => {
                    self.written += n as u64;
                    self.last_byte = Some(rest[n - 1]);
                    rest = &rest[n..];
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    self.incomplete = true;
                    break;
                }
            }
        }
        self.remaining -= kept as u64;
        self.incomplete |= kept < buf.len();
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

impl<W: io::Write> StepLog<W> {
    /// Append a supervisor diagnostic line directly to the log file, starting on
    /// a fresh line when child output did not end with one. Bypasses `remaining`
    /// so a full log budget does not hide why a step was stopped.
    fn append_line(&mut self, line: &str) {
        let prefix = match self.last_byte {
            Some(b) if b != b'\n' => "\n",
            _ => "",
        };
        let text = format!("{prefix}{line}\n");
        if self.file.write_all(text.as_bytes()).is_err() {
            self.incomplete = true;
        } else {
            self.last_byte = Some(b'\n');
        }
    }

    fn drain(
        &mut self,
        mut reader: std::process::ChildStdout,
        finish: &std::sync::atomic::AtomicBool,
    ) {
        use std::io::{Read, Write};
        let mut buf = vec![0u8; 64 << 10];
        loop {
            let finished = finish.load(std::sync::atomic::Ordering::Acquire);
            if self.incomplete && finished {
                break;
            }
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let _ = self.write_all(&buf[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    // Drain already buffered data, then release the log even
                    // if a descendant keeps the pipe open.
                    if finished {
                        break;
                    }
                    std::thread::park_timeout(Duration::from_millis(10));
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    self.incomplete = true;
                    break;
                }
            }
        }
    }
}

#[cfg(all(test, feature = "integration"))]
type GateProbe = Box<dyn FnOnce(&std::process::Child) + Send>;
#[cfg(all(test, feature = "integration"))]
pub(crate) type ResultProbe = Arc<dyn Fn(&std::fs::File) + Send + Sync>;

/// Why nothing starts after a cap that ended without its result, and the way past that.
/// The start of the tester looks again, and a start of the host ends every command.
pub(crate) const RECOVERY: &str =
    "cap recovery required: `hgl-ai restart HOST` of this tester's host clears that";

/// The one profile that this unit asks cap for. `tests/cap.rs` asks the real cap for
/// it (hgl-ai#3006).
pub const PROFILE: &str = "test";

/// The start of a cap command line. `program` is cap itself, or the `hgl-ai` that has it.
fn cap_command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut command = Command::new(program);
    if Path::new(command.get_program())
        .file_name()
        .is_some_and(|p| p == "hgl-ai")
    {
        command.arg("cap");
    }
    command
}

/// One command about to start, recorded or not.
pub struct Launch {
    #[cfg(all(test, feature = "integration"))]
    before_result: Option<ResultProbe>,
    #[cfg(all(test, feature = "integration"))]
    before_permit: Option<GateProbe>,
    #[cfg(all(test, feature = "integration"))]
    after_permit: Option<GateProbe>,
    pub(super) log_budget: u64,
    pub(super) packed: bool,
    fenced: super::Fence,
    recorded: Option<(Held, Method)>,
    roots: Vec<PathBuf>,
    /// Directories that the command may read and not write.
    pub(super) readable: Vec<PathBuf>,
    pub(super) resource_notes: Vec<String>,
    /// The one directory below which the command may have named Unix sockets.
    pub(super) sockets: Option<PathBuf>,
    /// The command may open a pseudo-terminal.
    pub(super) terminal: bool,
    diagnostics: Option<PathBuf>,
    /// Private temporary directory retained with the workspace if cap cannot prove drainage.
    pub(super) temp: Option<tempfile::TempDir>,
    pub(super) registration: Option<crate::driver::SliceRegistration>,
    /// The slice of all steps, in which cap makes the scope of this one.
    slice: Option<String>,
    share: Arc<Share>,
    /// The nice value of the command, where the steps have no such slice.
    nice: Option<i32>,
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
    /// The names of those records.
    pub kept: Vec<String>,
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
        Launcher {
            share: Arc::new(Share::of(&dir, method == Method::Scope)),
            weight: None,
            #[cfg(all(test, feature = "integration"))]
            before_result: None,
            #[cfg(all(test, feature = "integration"))]
            marks: Vec::new(),
            fenced: Default::default(),
            #[cfg(test)]
            pause: None,
            recorder: Some(Arc::new(Recorder {
                records: Records::new(dir),
                method,
            })),
            own: None,
        }
    }

    /// Go by `weight`, the setting `cpu_weight`, which is read again at each use.
    pub fn following_weight(mut self, weight: impl Fn() -> u32 + Send + Sync + 'static) -> Self {
        self.weight = Some(Arc::new(weight));
        self
    }

    /// How the steps share the processors.
    pub fn share(&self) -> &Share {
        &self.share
    }

    /// Start the packed steps by a copy of `program` in `dir`, whatever becomes of its file.
    pub fn keep_program(&mut self, dir: &Path, program: std::fs::File) -> io::Result<()> {
        self.own = Some(Arc::new(super::own::Own::keep(dir, program)?));
        Ok(())
    }

    /// The program that a packed step starts by.
    pub(super) fn program(&self) -> io::Result<PathBuf> {
        match &self.own {
            Some(own) => Ok(own.path().to_owned()),
            None => packed::executable(),
        }
    }

    pub fn records(&self) -> Option<&Records> {
        self.recorder.as_ref().map(|r| &r.records)
    }

    /// Whether this launcher's containers prove themselves empty (cgroups); `None` when
    /// it records nothing.
    pub fn proves_empty(&self) -> Option<bool> {
        self.recorder.as_ref().map(|r| r.method == Method::Scope)
    }

    pub fn fenced(&self) -> bool {
        self.why().is_some()
    }
    pub fn why(&self) -> Option<super::Why> {
        self.fenced.why()
    }

    /// An error while no command may start.
    pub fn check(&self) -> io::Result<()> {
        self.fenced.permit(|| Ok(()))
    }

    /// Re-evaluate the fence against on-disk launch records without modifying them.
    /// Clears `Pending` once recovery has removed all dead records, keeps claims/launches
    /// blocked while any orphaned record exists, and upgrades to `Unproven` if any dead
    /// record cannot be proven exited.
    pub fn recheck(&self) -> io::Result<()> {
        if self.why() == Some(super::Why::Unproven) {
            return Err(io::Error::other(RECOVERY));
        }
        if let Some(r) = &self.recorder {
            match inspect_dead(&r.records) {
                Ok(DeadState::Clear) => {
                    if self.why() == Some(super::Why::Pending) {
                        self.fenced.look(Some(false));
                    }
                }
                Ok(DeadState::Pending) => {
                    self.fenced.mark_pending();
                    return Err(io::Error::other(super::Why::Pending.text()));
                }
                Ok(DeadState::Busy) => {
                    if self.why() == Some(super::Why::Pending) {
                        return Err(io::Error::other(super::Why::Pending.text()));
                    }
                }
                Ok(DeadState::Unproven) => {
                    self.fenced.look(Some(true));
                    return Err(io::Error::other(RECOVERY));
                }
                Err(e) => {
                    self.fenced.look(None);
                    return Err(e);
                }
            }
        }
        self.check()
    }

    /// What `health` reports for this launcher, checking on-disk launch records read-only so
    /// every live tester on the host (active, draining, or standby) sees an unproven cap exit.
    pub fn health_why(&self) -> Option<super::Why> {
        if self.why() == Some(super::Why::Unproven) {
            return Some(super::Why::Unproven);
        }
        let Some(r) = &self.recorder else {
            return self.why();
        };
        match inspect_dead(&r.records) {
            Ok(DeadState::Unproven) => {
                self.fenced.look(Some(true));
                Some(super::Why::Unproven)
            }
            Ok(DeadState::Pending) => self.why().or(Some(super::Why::Pending)),
            Ok(DeadState::Busy) => self.why(),
            Ok(DeadState::Clear) => {
                if self.why() == Some(super::Why::Pending) {
                    self.fenced.look(Some(false));
                }
                self.why()
            }
            Err(_) => Some(super::Why::Unseen),
        }
    }

    /// Record a command that is about to start: `what` it is and everything it may write.
    pub fn start(&self, what: &str, roots: &[&Path]) -> io::Result<Launch> {
        self.recheck()?;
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
                boot: hgl_ai_kit::way::boot_id(),
            })?;
            Some((held, r.method))
        } else {
            None
        };
        let writable = roots.iter().map(|p| p.to_path_buf());
        #[cfg(all(test, feature = "integration"))]
        let writable = writable.chain(self.marks.iter().cloned());
        Ok(Launch {
            #[cfg(all(test, feature = "integration"))]
            before_result: self.before_result.clone(),
            #[cfg(all(test, feature = "integration"))]
            before_permit: None,
            #[cfg(all(test, feature = "integration"))]
            after_permit: None,
            log_budget: PIPED_LOG_BYTES,
            packed: false,
            fenced: self.fenced.clone(),
            recorded,
            roots: writable.collect(),
            readable: Vec::new(),
            resource_notes: Vec::new(),
            sockets: None,
            terminal: false,
            diagnostics: None,
            temp: None,
            registration: None,
            slice: self.share.slice().map(str::to_owned),
            nice: self.weight.as_ref().and_then(|w| self.share.nice(w())),
            share: self.share.clone(),
        })
    }
    /// A session around cap cannot prove anything about its inner command.
    /// Wait for cap itself to finish draining descendants. Retain unknown
    /// records and their tree claims, including legacy outer sessions.
    pub fn take_over(&self) -> io::Result<Survey> {
        let survey = self.survey()?;
        self.fenced
            .reset(!survey.unproven.is_empty() || survey.live != 0);
        Ok(survey)
    }
    /// The same while live testers may have commands (hgl-ai#7288): those are left alone.
    /// It never lifts a fence, which can be of a cap of this process. After an error no
    /// command starts until a later call succeeds.
    pub fn take_over_beside(&self) -> io::Result<Survey> {
        let survey = self.survey();
        self.fenced
            .look(survey.as_ref().ok().map(|s| !s.unproven.is_empty()));
        survey
    }
    fn survey(&self) -> io::Result<Survey> {
        let Some(r) = &self.recorder else {
            return Ok(Survey::default());
        };
        match survey(&r.records, &|| false, &|| self.pause()) {
            Ok(done) => Ok(done.expect("nothing stops it").0),
            Err(e) if e.kind() == io::ErrorKind::NotFound && !r.records.dir().try_exists()? => {
                Ok(Survey::default())
            }
            Err(e) => Err(e),
        }
    }
    fn pause(&self) {
        #[cfg(test)]
        if let Some(pause) = &self.pause {
            return pause();
        }
        pause();
    }
    /// Whether a command may start now, by a look at what other testers let go
    /// (hgl-ai#8186). `false`: cancelled meanwhile.
    pub(crate) fn none_lost(&self, cancel: &Cancel) -> io::Result<bool> {
        match &self.recorder {
            Some(r) if r.records.dir().try_exists()? => {
                let clear = none_lost(&r.records, &self.fenced, cancel, &|| self.pause())?;
                Ok(clear.is_some())
            }
            _ => {
                self.fenced.look(Some(false));
                Ok(true)
            }
        }
    }
}

/// Read-only view of orphaned launch records in `records/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeadState {
    /// No orphaned launch records exist on disk.
    Clear,
    /// The records directory gate is held by a concurrent launch or recovery scan.
    Busy,
    /// At least one orphaned record exists and can still be recovered without a host restart.
    Pending,
    /// At least one orphaned record has exited without proof of drainage and requires a host
    /// restart.
    Unproven,
}

/// Inspect `records` without mutating files or signalling processes. Used by admission,
/// health checks, and pending-fence rechecks across all live testers on the host.
pub(crate) fn inspect_dead(records: &Records) -> io::Result<DeadState> {
    let dir = records.dir();
    if !dir.try_exists()? {
        return Ok(DeadState::Clear);
    }
    let Some(_gate) = FileLock::try_dir(dir)? else {
        return Ok(DeadState::Busy);
    };
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(DeadState::Clear),
        Err(e) => return Err(e),
    };
    let mut nonces = std::collections::BTreeSet::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().and_then(|e| e.to_str()) == Some("json")
            && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
            && crate::container::valid_nonce(stem)
        {
            nonces.insert(stem.to_owned());
        }
    }
    let mut has_pending = false;
    let here = hgl_ai_kit::way::boot_id();
    for nonce in nonces {
        let lock_path = dir.join(format!("{nonce}.lock"));
        let _held = match FileLock::try_lock_existing(&lock_path)? {
            Some(lock) if lock.is_at(&lock_path) => Some(lock),
            Some(_) => continue,
            None if lock_path.try_exists()? => continue,
            None => None,
        };
        let json = dir.join(format!("{nonce}.json"));
        if !json.try_exists()? {
            continue;
        }
        let record = super::record::read(&json).ok().filter(|r| r.nonce == nonce);
        let cap_path = dir.join(format!("{nonce}.cap"));
        let past = if record.is_none() && super::record::blank(&json).unwrap_or(false) {
            !super::record::cap_held(&cap_path)
        } else {
            let ran = record
                .as_ref()
                .and_then(|r| r.boot.clone())
                .or_else(|| super::record::read_boot(dir, &nonce));
            ran.is_some() && here.is_some() && ran != here
        };
        if past {
            has_pending = true;
            continue;
        }
        let Some(record) = record else {
            return Ok(DeadState::Unproven);
        };
        match &record.container {
            Container::Gate | Container::CapSetup | Container::Cap { .. } => {
                let Ok(file) = std::fs::File::open(&cap_path) else {
                    return Ok(DeadState::Unproven);
                };
                if !FileLock::try_file(&file)? {
                    has_pending = true;
                    continue;
                }
                if cap_proven(&record.container, file).unwrap_or(false) {
                    has_pending = true;
                } else {
                    return Ok(DeadState::Unproven);
                }
            }
            Container::Session { sid: None, .. } => {
                has_pending = true;
            }
            #[cfg(target_os = "macos")]
            Container::Profile { .. } => {
                has_pending = true;
            }
            _ => return Ok(DeadState::Unproven),
        }
    }
    Ok(if has_pending {
        DeadState::Pending
    } else {
        DeadState::Clear
    })
}

fn cap_proven(container: &Container, file: std::fs::File) -> io::Result<bool> {
    if *container == Container::CapSetup {
        // The supervisor exited without authorization to run the test.
        return Ok(true);
    }
    if *container == Container::Gate && file.metadata()?.len() == NO_START.len() as u64 {
        use std::io::Read;
        let mut bytes = [0; NO_START.len()];
        (&file).read_exact(&mut bytes)?;
        return Ok(bytes == *NO_START);
    }
    Ok(matches!(
        cap_output(file, Box::new(io::sink()))?,
        CapReply::Result(_)
    ))
}

/// Between two looks at what another process holds.
fn pause() {
    std::thread::sleep(Duration::from_millis(20));
}

/// End what other testers let go, and keep both another look and the loss of a command
/// ([`Launch::finish`]) out until the answer is dropped. An error: a command of theirs may
/// still run, or that cannot be seen. Only the first raises the fence, as nobody has to look
/// again for the second. `None`: cancelled.
fn none_lost(
    records: &Records,
    fenced: &super::Fence,
    cancel: &Cancel,
    pause: &dyn Fn(),
) -> io::Result<Option<FileLock>> {
    if let Some(why @ (super::Why::Unproven | super::Why::Unseen)) = fenced.why() {
        return Err(io::Error::other(why.text()));
    }
    match survey(records, &|| cancel.is_cancelled(), pause)? {
        Some((s, gate)) if s.unproven.is_empty() => {
            fenced.look(Some(false));
            Ok(Some(gate))
        }
        Some(_) => {
            fenced.raise();
            Err(io::Error::other(RECOVERY))
        }
        None => Ok(None),
    }
}

/// Look until no cap of a former tester is left to wait for. The answer is of one look at
/// all records, with the lock on their directory, which it still has. No wait has that
/// lock: meanwhile others can look, and can let more go. `None`: `stop` said so.
fn survey(
    records: &Records,
    stop: &dyn Fn() -> bool,
    pause: &dyn Fn(),
) -> io::Result<Option<(Survey, FileLock)>> {
    let mut s = Survey::default();
    let mut told = std::collections::BTreeSet::new();
    while !stop() {
        if let Some(gate) = FileLock::try_dir(records.dir())?
            && !scan(records, &mut s, &mut told)?
        {
            s.live = records.live()?;
            return Ok(Some((s, gate)));
        }
        pause();
    }
    Ok(None)
}

/// One look, added to `s`. Whether a cap still has to end. `told` has those that were
/// signalled.
fn scan(
    records: &Records,
    s: &mut Survey,
    told: &mut std::collections::BTreeSet<String>,
) -> io::Result<bool> {
    let mut waits = false;
    s.dead = s.proven;
    s.unproven.clear();
    s.kept.clear();
    for dead in records.dead()? {
        s.dead += 1;
        if dead.past() {
            dead.remove()?;
            s.proven += 1;
            continue;
        }
        let nonce = dead.nonce().to_owned();
        let Some(record) = dead.record.clone() else {
            s.unproven.push(None);
            s.kept.push(nonce);
            continue;
        };
        match &record.container {
            Container::Gate | Container::CapSetup | Container::Cap { .. } => {
                let path = records.dir().join(format!("{}.cap", record.nonce));
                let file = std::fs::File::open(path);
                if let Ok(file) = &file {
                    let first = !told.contains(&nonce);
                    if first
                        && let Container::Cap { pid, leader } = &record.container
                        && let Ok(process) = crate::procs::Process::open(*pid)
                        && process.start_token().ok() == Some(*leader)
                        && process.signal(libc::SIGTERM).is_ok()
                    {
                        s.killed += 1;
                    }
                    // stderr holds this flock from before exec until cap exits.
                    if !FileLock::try_file(file)? {
                        if first {
                            tracing::warn!(record = %nonce, "the start waits for the cap of a \
                                former tester to end; `hgl-ai restart HOST` of this host ends it");
                        }
                        told.insert(nonce);
                        waits = true;
                        continue;
                    }
                }
                let proven = file.and_then(|file| cap_proven(&record.container, file));
                if matches!(proven, Ok(true)) {
                    dead.remove()?;
                    s.proven += 1;
                } else {
                    s.unproven.push(Some(record.roots));
                    s.kept.push(nonce);
                }
            }
            Container::Session { sid: None, .. } => {
                // The gate cannot have received its permit.
                dead.remove()?;
                s.proven += 1;
            }
            #[cfg(target_os = "macos")]
            Container::Profile { sid, leader, .. } => {
                let tree = dead.profile_tree()?;
                s.killed += tree.recover(Some((*sid, *leader)))?;
                s.proven += 1;
                dead.remove()?;
            }
            _ => {
                s.unproven.push(Some(record.roots));
                s.kept.push(nonce);
            }
        }
    }
    Ok(waits)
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
    copy_settings(cmd, &mut c);
    c
}

/// Give `to` the environment changes of `from`, removals too, and its working directory.
fn copy_settings(from: &Command, to: &mut Command) {
    for (k, v) in from.get_envs() {
        match v {
            Some(v) => to.env(k, v),
            None => to.env_remove(k),
        };
    }
    if let Some(d) = from.get_current_dir() {
        to.current_dir(d);
    }
}

impl Launch {
    pub fn nonce(&self) -> Option<&str> {
        self.recorded
            .as_ref()
            .map(|(h, _)| h.record().nonce.as_str())
    }

    /// `cmd` carrying the nonce: in its environment, and as the first assignment of an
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
                .args(cmd.get_args().skip(1));
            copy_settings(cmd, &mut c);
            c
        } else {
            copy(cmd)
        };
        c.env(NONCE_ENV, nonce);
        c
    }

    /// Test stdout and stderr share one pipe. A supervisor thread
    /// copies at most 64 MiB of it into `log`. The child never has a descriptor of the
    /// log file, which it could seek, truncate or keep after the build. The copier has
    /// ended and released `log` before this returns, even if a descendant holds the pipe.
    pub fn run_piped(
        mut self,
        cmd: &Command,
        spec: CapSpec,
        log: &Path,
        cancel: &Cancel,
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
        let mut output = StepLog {
            file,
            remaining: self.log_budget,
            written: 0,
            incomplete: false,
            last_byte: None,
        };
        let notes = std::mem::take(&mut self.resource_notes);
        let mut r = self.capped(cmd, spec, &mut output, cancel, r);
        // Supervisor messages cannot count as tests or match a failure pattern.
        for line in notes {
            r.parsed_bytes = Some(output.written);
            output.append_line(&line);
        }
        record_stop_reason(&mut r, &spec, &mut output);
        r.output_incomplete = output.incomplete;
        r
    }

    fn capped(
        mut self,
        cmd: &Command,
        spec: CapSpec,
        output: &mut StepLog,
        cancel: &Cancel,
        mut r: StepRun,
    ) -> StepRun {
        use std::io::Read;
        use std::os::unix::process::CommandExt;
        #[cfg(all(test, feature = "integration"))]
        let mut command = cap_command(
            std::env::var_os("HGL_AI_TEST_CAP")
                .map(PathBuf::from)
                .unwrap_or_else(|| Path::new("tests/support/cap").canonicalize().unwrap()),
        );
        #[cfg(not(all(test, feature = "integration")))]
        let mut command =
            cap_command(std::env::var_os("HGL_AI_CAP").unwrap_or_else(|| "cap".into()));
        command
            .arg(format!("{}B", spec.mem_bytes))
            .args(["--profile", PROFILE]);
        if let Some(time) = spec.time {
            command
                .arg("--time")
                .arg(format!("{}s", time.as_secs().max(1)));
        }
        command
            .arg("--kill-after")
            .arg(format!("{}s", spec.kill_after.as_secs()));
        if !spec.address_limit {
            command.arg("--no-address-limit");
        }
        mark_pooled(&mut command, spec.pooled);
        join_slice(&mut command, self.slice.as_deref());
        for root in &self.roots {
            command.arg("--writable").arg(root);
        }
        for dir in &self.readable {
            command.arg("--readable").arg(dir);
        }
        if let Some(dir) = &self.sockets {
            command.arg("--sockets").arg(dir);
        }
        if self.terminal {
            command.arg("--terminal");
        }
        if self.packed {
            // Grant the tester executable itself. Recipe variables are data
            // until the helper spawns the actual packed program.
            command
                .arg("--")
                .arg(cmd.get_program())
                .args(cmd.get_args());
        } else {
            // Redirect diagnostics in a trusted shell
            // before exec, so even a detached child cannot inherit this pipe.
            command.args(["--", "/bin/sh", "-c"]);
            let start = r#"printf R && IFS= read -r start && [ "$start" = run ] || exit 125; exec </dev/null;"#;
            if let Some(path) = &self.diagnostics {
                command
                    .arg(format!(r#"{start} file=$1; shift; exec "$@" 2>"$file""#))
                    .arg("capture")
                    .arg(path);
            } else {
                command
                    .arg(format!(r#"{start} exec "$@" 2>&1"#))
                    .arg("step");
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
        }
        if let Some(dir) = cmd.get_current_dir() {
            command.current_dir(dir);
        }
        if let Some(temp) = &self.temp {
            command
                .env("TMPDIR", temp.path())
                .env("TMP", temp.path())
                .env("TEMP", temp.path());
        }
        let mut gated = gate(&self.tag(&command));
        gated.stdin(Stdio::piped()).stdout(Stdio::piped());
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
        let mut held_back = false;
        let started = Instant::now();
        let result = (|| -> io::Result<()> {
            // A private descriptor for cap only. The trusted redirect above
            // closes it before invoking the test, even through env -i.
            let evidence = if let Some((held, _)) = &self.recorded {
                std::fs::File::create_new(held.evidence())?
            } else if let Some(temp) = &self.temp {
                tempfile::tempfile_in(temp.path())?
            } else {
                tempfile::tempfile()?
            };
            evidence.lock()?;
            gated.stderr(evidence.try_clone()?);
            if cancel.is_cancelled() {
                r.stopped = true;
                return Ok(());
            }
            let mut child = start_child(&mut gated)?;
            drop(gated);
            // The gate waits for its permit, so cap and the step begin with it.
            if let Some(nice) = self.nice {
                self.share.lower(child.id(), nice);
            }
            let Some(leader) = self.permit_gate(&mut child, cancel)? else {
                r.stopped = true;
                return Ok(());
            };
            #[cfg(all(test, feature = "integration"))]
            if let Some(after) = self.after_permit.take() {
                after(&child);
            }
            // The trusted command inside cap acknowledges that forwarding
            // is installed. Only then can we release it and arm TERM.
            let mut reader = child.stdout.take().unwrap();
            let mut ready = [0];
            let mut input = child.stdin.take().unwrap();
            let armed = if reader.read_exact(&mut ready).is_ok()
                && ready == packed::THERE
                && rustix::fs::fcntl_setfl(&reader, rustix::fs::OFlags::NONBLOCK).is_ok()
            {
                let started = self.start_command(child.id(), leader, &mut input, cancel);
                held_back = matches!(started, Ok(None));
                started.unwrap_or_else(|e| {
                    r.error = Some(e.to_string());
                    None
                })
            } else {
                None
            };
            let denied = r.error.clone();
            // Cancellation or owner loss before the second permit is EOF
            // for the trusted command. Cap still drains and reports normally.
            drop(input);
            let status = if let Some((pid, _hook)) = armed {
                r.launched = Some(started);
                let finish = std::sync::atomic::AtomicBool::new(false);
                let (status, lost) = std::thread::scope(|scope| {
                    let copier = scope.spawn(|| output.drain(reader, &finish));
                    let exited = wait_for_exit(&child);
                    *pid.lock().unwrap() = None;
                    let status = reap(&child);
                    finish.store(true, std::sync::atomic::Ordering::Release);
                    copier.thread().unpark();
                    (exited.and(status), copier.join().is_err())
                });
                output.incomplete |= lost;
                status
            } else {
                drop(reader);
                reap(&child)
            };
            let (status, used) = status?;
            cpu = Some(used);
            // Retire a reaped setup even if it exited before readiness with
            // only a diagnostic. A Cap record still requires the drain proof.
            if self
                .recorded
                .as_ref()
                .is_some_and(|(held, _)| held.record().container == Container::CapSetup)
                && let Some((held, _)) = self.recorded.take()
            {
                held.remove()?;
            }
            let status = status
                .code()
                .ok_or_else(|| io::Error::other("cap interrupted"))?;
            use std::io::Seek;
            let mut evidence = evidence;
            #[cfg(all(test, feature = "integration"))]
            if let Some(probe) = &self.before_result {
                probe(&evidence);
            }
            evidence.rewind()?;
            let reply = cap_output(evidence, output)?;
            r.packed_final_missing =
                self.packed && !matches!(&reply, CapReply::Result(out) if out.packed_final_started);
            let missing_launch = self.packed
                && matches!(&reply, CapReply::Result(out)
                if !out.stopped && !out.memory_limit && !out.time_limit && out.packed_exit != Some(out.command_status));
            let refused = match &reply {
                CapReply::Result(out) => out.packed_refused.clone(),
                CapReply::Error(_) => None,
            };
            let complete = matches!(reply, CapReply::Result(_));
            apply_reply(&mut r, status, reply)?;
            if missing_launch || (r.launched.is_none() && r.error.is_none()) {
                r.launched = None;
                r.exit = None;
                r.error = Some(match refused {
                    Some(Refused { why, mark, unfit }) => {
                        r.unfit = unfit;
                        r.absent = mark == packed::ABSENT;
                        r.blocked = mark == packed::BLOCKED;
                        let why = crate::redact::single_line(&why, 240);
                        match r.blocked {
                            true => why,
                            false => format!("test command could not start: {why}"),
                        }
                    }
                    None => "test command could not start or report its exit".into(),
                });
            }
            // The command only saw its input end. This is why.
            if denied.is_some() {
                r.error = denied;
            }
            if complete && let Some((held, _)) = self.recorded.take() {
                held.remove()?;
            }
            // Cap ended in order, and its command only saw its input end.
            if complete && held_back {
                r = StepRun {
                    held_back,
                    ..StepRun::default()
                };
            }
            Ok(())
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
    // The first permit only starts cap. No signal hook is safe here.
    fn permit_gate(
        &mut self,
        child: &mut std::process::Child,
        cancel: &Cancel,
    ) -> io::Result<Option<u64>> {
        use std::io::Write;
        let decision = (|| {
            let leader = if let Some((held, _)) = &mut self.recorded {
                let leader = leader_token(child.id())?;
                held.set_container(Container::CapSetup)?;
                leader
            } else {
                0
            };
            #[cfg(all(test, feature = "integration"))]
            if let Some(before) = self.before_permit.take() {
                before(child);
            }
            // This can wait for the hub, so it comes before cap. Cap can wait for memory in
            // its turn, so the launch inside it looks again.
            if !cancel.goes_on() {
                return Ok(None);
            }
            // A concurrent fork can briefly hold a dead gate's read end.
            if child.try_wait()?.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "gate exited before permit",
                ));
            }
            child.stdin.as_mut().unwrap().write_all(b"go\n")?;
            Ok(Some(leader))
        })();
        if !matches!(decision, Ok(Some(_))) {
            drop(child.stdin.take());
            child.wait()?;
            if let Some((held, _)) = self.recorded.take() {
                held.remove()?;
            }
        }
        decision
    }

    fn start_command(
        &mut self,
        child: u32,
        leader: u64,
        input: &mut impl io::Write,
        cancel: &Cancel,
    ) -> io::Result<Option<(SignalTarget, super::Hook)>> {
        // A command that another tester lost by now counts. Up to the permit no other look
        // can hide one, and the wait for it is outside the lock of `cancel`.
        let _gate = match &self.recorded {
            Some((held, _)) => match none_lost(&held.records(), &self.fenced, cancel, &pause)? {
                None => return Ok(None),
                gate => gate,
            },
            None => None,
        };
        cancel.launch(|| {
            let pid = Arc::new(std::sync::Mutex::new(Some(child)));
            let active = pid.clone();
            if let Some((held, _)) = &mut self.recorded {
                held.set_container(Container::Cap { pid: child, leader })?;
            }
            // The fence can be up since this launch was made.
            self.fenced.permit(|| input.write_all(b"run\n"))?;
            if let Some(registration) = &self.registration {
                registration.started(self.nonce().map(str::to_owned));
            }
            Ok((pid, move || {
                if let Some(pid) = *active.lock().unwrap() {
                    // SAFETY: the child cannot be reaped while the signal lock is held.
                    unsafe {
                        libc::kill(pid as i32, libc::SIGTERM);
                    }
                }
            }))
        })
    }

    fn finish(&mut self, child: Option<&std::process::Child>) {
        let Some((held, _)) = self.recorded.take() else {
            return;
        };
        let record = held.record();
        if matches!(
            record.container,
            Container::Cap { .. } | Container::CapSetup | Container::Gate
        ) {
            // The recorded container may still use the directory. Recovery keeps
            // the run's scratch until it can prove the container has ended.
            if let Some(temp) = self.temp.take() {
                let _ = temp.keep();
            }
            let fenced = &self.fenced;
            held.lose(&FileLock::try_file, &pause, || fenced.mark_pending());
            return;
        }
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
        let _ = held.remove();
    }
}
impl Drop for Launch {
    fn drop(&mut self) {
        self.finish(None);
    }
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
/// Why the launcher ran no program to its end.
#[derive(Clone)]
struct Refused {
    why: String,
    /// What kind of reason it is, as the launcher marks its line.
    mark: &'static str,
    /// The path of the workspace that is the reason, and the cause.
    unfit: Option<(PathBuf, String)>,
}
#[derive(serde::Deserialize)]
struct Outcome {
    #[serde(skip)]
    packed_exit: Option<i32>,
    #[serde(skip)]
    packed_final_started: bool,
    #[serde(skip)]
    packed_refused: Option<Refused>,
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
fn apply_reply(r: &mut StepRun, status: i32, reply: CapReply) -> io::Result<()> {
    let outcome = match reply {
        CapReply::Result(outcome) => outcome,
        CapReply::Error(message) if matches!(status, 1 | 2 | 125 | 126 | 127) => {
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

fn record_stop_reason<W: io::Write>(r: &mut StepRun, spec: &CapSpec, output: &mut StepLog<W>) {
    if let Some(line) = stop_diagnostic(r, spec) {
        r.parsed_bytes = Some(output.written);
        output.append_line(&line);
    }
}

fn cap_output(mut reader: impl io::Read, mut dest: impl io::Write) -> io::Result<CapReply> {
    let mut bytes = [0; 8192];
    let mut line = Vec::new();
    let mut result: Option<Outcome> = None;
    let mut packed_exit = None;
    let mut packed_final_started = false;
    let mut packed_refused = None;
    let mut unfit = None;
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
                if !long_line && line == packed::FINAL_STARTED.as_bytes() {
                    packed_final_started = true;
                } else if !long_line && let Some(code) = line.strip_prefix(packed::EXIT.as_bytes())
                {
                    packed_exit = std::str::from_utf8(code).ok().and_then(|s| s.parse().ok());
                } else if !long_line && let Some(path) = line.strip_prefix(packed::UNFIT.as_bytes())
                {
                    use std::os::unix::ffi::OsStringExt;
                    let pair = serde_json::from_slice::<(Vec<u8>, String)>(path).ok();
                    unfit =
                        pair.map(|(path, why)| (std::ffi::OsString::from_vec(path).into(), why));
                } else if !long_line
                    && let Some((why, mark)) = [packed::REFUSED, packed::ABSENT, packed::BLOCKED]
                        .into_iter()
                        .find_map(|mark| Some((line.strip_prefix(mark.as_bytes())?, mark)))
                {
                    let why = String::from_utf8_lossy(why).into_owned();
                    packed_refused = Some(Refused {
                        why,
                        mark,
                        unfit: unfit.take(),
                    });
                } else if !long_line
                    && let Ok(value) = serde_json::from_slice::<serde_json::Value>(&line)
                    && value["cap"] == "result"
                {
                    result = serde_json::from_value(value).ok();
                    if let Some(out) = &mut result {
                        out.packed_exit = packed_exit;
                        out.packed_final_started = packed_final_started;
                        out.packed_refused = packed_refused.take();
                    }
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
fn leader_token(pid: u32) -> io::Result<u64> {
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

const NO_START: &[u8; 21] = b"tester-gate:no-start\n";

/// On owner loss before permission, leave proof that no command ran.
/// SIG_IGN survives exec. Cap replaces it with its forwarding handler before
/// spawning the command and restores it after draining the tree. Late TERM
/// from cancellation or takeover must let cap finish writing its result.
const GATE: &str = r#"
if ! IFS= read -r go || [ "$go" != go ]; then
    echo tester-gate:no-start >&2
    exit 125
fi
trap '' TERM
"#;

/// Set on cap alone: what a recipe or a checkout sets reaches only cap's child.
fn mark_pooled(cap: &mut Command, pooled: bool) {
    if pooled {
        cap.env(POOLED_ENV, "1");
    } else {
        cap.env_remove(POOLED_ENV);
    }
}

/// Have cap make its scope in `slice`. Without one it goes by what the tester has.
fn join_slice(cap: &mut Command, slice: Option<&str>) {
    if let Some(slice) = slice {
        cap.env(SLICE_ENV, slice);
    }
}

/// `cmd` behind [`GATE`]: the same program, arguments, environment and directory.
fn gate(cmd: &Command) -> Command {
    let handoff = r#"exec "$@""#;
    // A shell started with TERM ignored cannot install a trap. Source the
    // shell double in this gate so it can model cap's sigaction calls.
    #[cfg(all(test, feature = "integration"))]
    let handoff = if Path::new(cmd.get_program()).ends_with("tests/support/cap") {
        r#"fixture=$1; shift; . "$fixture""#
    } else {
        handoff
    };
    let mut g = Command::new("/bin/sh");
    g.arg("-c")
        .arg(format!("{GATE}{handoff}"))
        .arg("hgl-ai-gate")
        .arg(cmd.get_program())
        .args(cmd.get_args());
    copy_settings(cmd, &mut g);
    g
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

    crate::integration_items!("src_exec_launch_tests.rs");

    #[test]
    fn unproven_takeover_keeps_the_record_and_blocks_new_launches() {
        for container in [
            Container::Gate,
            Container::Cap {
                pid: std::process::id(),
                leader: u64::MAX,
            },
        ] {
            let dir = tempfile::tempdir().unwrap();
            let launcher = Launcher::recorded(dir.path().join("records"), Method::Rlimit);
            let mut launch = launcher.start("step", &[dir.path()]).unwrap();
            let (mut held, _) = launch.recorded.take().unwrap();
            held.set_container(container).unwrap();
            let path = held.evidence();
            std::fs::write(&path, b"cap: setup refused\n").unwrap();
            drop(held);
            for _ in 0..2 {
                let survey = launcher.take_over().unwrap();
                assert_eq!(
                    survey.unproven,
                    vec![Some(vec![dir.path().display().to_string()])]
                );
                assert_eq!(survey.kept.len(), 1);
                assert!(launcher.start("step", &[]).is_err());
                assert!(path.exists());
            }
            // The host starts again, which no command outlives.
            let json = path.with_extension("json");
            let mut record: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&json).unwrap()).unwrap();
            record["boot"] = "an earlier start".into();
            std::fs::write(&json, record.to_string()).unwrap();
            let survey = launcher.take_over().unwrap();
            assert_eq!((survey.proven, survey.kept.len()), (1, 0));
            assert!(!path.exists());
            assert!(launcher.start("step", &[]).is_ok());
        }
    }

    /// Nothing but the permit itself looks here (hgl-ai#8186).
    #[test]
    fn a_command_that_another_tester_lost_gets_the_next_one_no_permit() {
        let dir = tempfile::tempdir().unwrap();
        let lane = || Launcher::recorded(dir.path().join("records"), Method::Rlimit);
        let (earlier, next) = (lane(), lane());
        let mut lost = earlier.start("step", &[]).unwrap();
        let (held, _) = lost.recorded.as_mut().unwrap();
        held.set_container(Container::CapSetup).unwrap();
        let mut launch = next.start("step", &[]).unwrap();
        // It has no file of its cap, so nothing proves that it has ended.
        drop(lost);
        assert!(earlier.fenced() && !next.fenced());
        let mut input = Vec::new();
        let permit = launch.start_command(std::process::id(), 0, &mut input, &Cancel::default());
        assert_eq!(permit.err().unwrap().to_string(), RECOVERY);
        assert!(input.is_empty() && next.fenced());
    }

    /// The first look waits for the cap of one command, and another is lost meanwhile.
    #[test]
    fn a_command_that_is_lost_during_the_look_counts() {
        let dir = tempfile::tempdir().unwrap();
        let launcher = Launcher::recorded(dir.path().join("records"), Method::Rlimit);
        let command = || {
            let mut launch = launcher.start("step", &[]).unwrap();
            let (mut held, _) = launch.recorded.take().unwrap();
            held.set_container(Container::CapSetup).unwrap();
            held
        };
        let (orphan, later) = (command(), command());
        let records = orphan.records();
        let cap = FileLock::try_lock(&orphan.evidence()).unwrap().unwrap();
        drop(orphan);
        let meanwhile = std::cell::Cell::new(Some((cap, later)));
        let wait = || {
            // Nobody is kept out by the wait.
            assert!(FileLock::try_dir(records.dir()).unwrap().is_some());
            drop(meanwhile.take().expect("one wait"));
        };
        let fence = super::super::Fence::default();
        let look = none_lost(&records, &fence, &Cancel::default(), &wait);
        assert_eq!(look.err().unwrap().to_string(), RECOVERY);
        assert!(meanwhile.take().is_none() && fence.is_up());
    }

    /// Another tester is at its permit, and the lock fails before it is only taken.
    #[test]
    fn a_lost_command_is_kept_until_the_permit_of_another_tester_is_given() {
        let dir = tempfile::tempdir().unwrap();
        let launcher = Launcher::recorded(dir.path().join("records"), Method::Rlimit);
        let mut launch = launcher.start("step", &[]).unwrap();
        let (mut held, _) = launch.recorded.take().unwrap();
        held.set_container(Container::CapSetup).unwrap();
        let records = held.records();
        let (cancel, fence) = (Cancel::default(), super::super::Fence::default());
        let look = || none_lost(&records, &fence, &cancel, &|| panic!("a wait"));
        let permit = std::cell::Cell::new(Some(look().unwrap().expect("no command is lost")));
        let tries = std::cell::Cell::new(0);
        let take = |f: &std::fs::File| {
            tries.set(tries.get() + 1);
            match tries.get() {
                1 => Err(io::Error::from_raw_os_error(libc::ENOLCK)),
                _ => FileLock::try_file(f),
            }
        };
        let wait = || {
            assert_eq!(records.live().unwrap(), 1);
            if tries.get() == 2 {
                drop(permit.take());
            }
        };
        held.lose(&take, &wait, || {});
        assert_eq!((tries.get(), records.live().unwrap()), (3, 0));
        assert_eq!(look().err().unwrap().to_string(), RECOVERY);
    }

    #[test]
    fn a_cancel_ends_the_wait_for_another_look() {
        let dir = tempfile::tempdir().unwrap();
        let records = Records::new(dir.path().to_owned());
        let _look = FileLock::try_dir(dir.path()).unwrap().unwrap();
        let (cancel, fence) = (Cancel::default(), super::super::Fence::default());
        let look = none_lost(&records, &fence, &cancel, &|| cancel.cancel());
        assert!(look.unwrap().is_none());
        assert!(cancel.is_cancelled() && !fence.is_up());
    }

    // Installed boundary probe. The ordinary gate plays cap from the unit fixture.

    #[test]
    fn a_packed_exit_alone_does_not_prove_the_final_command_started() {
        let result = serde_json::json!({"cap":"result","status":1,"command_status":1,
            "memory_limit":false,"time_limit":false,"stopped":false});
        for started in [false, true] {
            let marker = if started {
                format!("{}\n", packed::FINAL_STARTED)
            } else {
                String::new()
            };
            let evidence = format!("{marker}{}1\n{result}\n", packed::EXIT);
            let mut log = Vec::new();
            let CapReply::Result(out) = cap_output(evidence.as_bytes(), &mut log).unwrap() else {
                panic!("missing cap result")
            };
            assert_eq!(out.packed_exit, Some(1));
            assert_eq!(out.packed_final_started, started);
            assert!(log.is_empty());
        }
    }

    #[test]
    fn a_refused_path_comes_with_its_cause() {
        let result = serde_json::json!({"cap":"result","status":125,"command_status":125,
            "memory_limit":false,"time_limit":false,"stopped":false});
        use std::os::unix::ffi::OsStrExt;
        // No UTF-8, and as text the same as another name.
        let path = Path::new(std::ffi::OsStr::from_bytes(b"a: b\n\xff"));
        let pair = (path.to_owned(), "leads out".to_owned());
        let line = serde_json::json!([path.as_os_str().as_bytes(), pair.1]);
        let (unfit, refused) = (packed::UNFIT, packed::REFUSED);
        let evidence = format!("{unfit}{line}\n{refused}a: b: leads out\n{result}\n");
        let mut log = Vec::new();
        let CapReply::Result(out) = cap_output(evidence.as_bytes(), &mut log).unwrap() else {
            panic!("missing cap result")
        };
        assert_eq!(out.packed_refused.unwrap().unfit, Some(pair));
        assert!(log.is_empty());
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

    #[tokio::test(start_paused = true)]
    async fn exit_125_is_a_refusal_without_a_result_and_the_commands_own_with_one() {
        let apply = |lines: &str| {
            let mut run = StepRun {
                launched: Some(tokio::time::Instant::now().into_std()),
                ..Default::default()
            };
            let reply = cap_output(lines.as_bytes(), io::sink()).unwrap();
            apply_reply(&mut run, 125, reply).unwrap();
            run
        };
        let why = "hgl-ai cap: not admitted: no room on this host";
        let refused = apply(&format!("{why}\n"));
        assert!(refused.launched.is_none() && refused.exit.is_none());
        assert_eq!(refused.error.as_deref(), Some(why));

        let result = serde_json::json!({"cap":"result","status":125,"command_status":125,
            "memory_limit":false,"time_limit":false,"stopped":false});
        let own = apply(&format!("{result}\n"));
        assert!(own.launched.is_some() && own.error.is_none());
        assert_eq!(own.exit, Some(125));
    }

    /// What `cmd` does to the variable `name`: `Some(None)` removes it.
    fn change<'a>(cmd: &'a Command, name: &str) -> Option<Option<&'a str>> {
        cmd.get_envs()
            .find(|(k, _)| *k == name)
            .map(|(_, v)| v.map(|v| v.to_str().unwrap()))
    }

    /// Let `cmd` set one variable, remove another and name `dir`.
    fn set_up(cmd: &mut Command, dir: &Path) {
        cmd.env("SET", "value")
            .env_remove("REMOVED")
            .current_dir(dir);
    }

    fn assert_set_up(cmd: &Command, dir: &Path) {
        assert_eq!(change(cmd, "SET"), Some(Some("value")));
        assert_eq!(change(cmd, "REMOVED"), Some(None));
        assert_eq!(cmd.get_current_dir(), Some(dir));
    }

    #[test]
    fn only_a_pooled_step_tells_cap_so_and_the_gate_keeps_it() {
        for (pooled, value) in [(true, Some("1")), (false, None)] {
            let mut cap = Command::new("cap");
            cap.args(["1G", "--", "true"]).env(POOLED_ENV, "forged");
            set_up(&mut cap, Path::new("/"));
            mark_pooled(&mut cap, pooled);
            // Pooled or not, its scope goes into the slice of all steps.
            join_slice(&mut cap, Some("app-x.slice"));
            let gated = gate(&cap);
            // Not pooled is an explicit removal: cap would else inherit the variable.
            assert_eq!(change(&gated, POOLED_ENV), Some(value));
            assert_eq!(change(&gated, SLICE_ENV), Some(Some("app-x.slice")));
            assert_set_up(&gated, Path::new("/"));
            // After `-c`, the script and its name.
            let args: Vec<_> = gated.get_args().skip(3).collect();
            assert_eq!(args, ["cap", "1G", "--", "true"]);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_probe_for_scopes_never_waits_for_room_on_the_host() {
        let probe = probe();
        let pooled = probe.get_envs().find(|(k, _)| *k == POOLED_ENV).unwrap();
        assert_eq!(pooled.1.and_then(|v| v.to_str()), Some("1"));
        assert!(probe.get_args().any(|a| a == "/usr/bin/true"));
    }

    /// The modules of the local executor and of the lane that drives it, each read for
    /// a child started, or a process signalled, other than through this launcher and its
    /// records' containers (BUILD-19). Code under
    /// `#[cfg(test)]` is not read.
    const MODULES: [(&str, &str); 6] = [
        ("exec/mod.rs", include_str!("mod.rs")),
        ("exec/local.rs", include_str!("local.rs")),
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
            if start {
                found.push((module.to_owned(), function.clone(), t.to_owned()));
            }
        }
        found
    }

    #[test]
    fn direct_spawn_is_only_in_the_launcher() {
        let found: Vec<_> = MODULES
            .iter()
            .flat_map(|(module, text)| direct_starts(module, text))
            .collect();
        assert!(
            found.is_empty(),
            "children started other than through exec::launch: {found:#?}"
        );
    }

    /// The check itself finds each way a child could start, in any module and function.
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
        for name in ["shell", "version"] {
            let text = text.replace("fn shell()", &format!("fn {name}()"));
            for module in ["exec/mod.rs", "exec/local.rs"] {
                let found = direct_starts(module, &text);
                let functions: Vec<_> = found.iter().map(|(_, f, _)| f.as_str()).collect();
                assert_eq!(
                    functions,
                    ["checkout", "evict", "evict", "stop", name],
                    "{module}: {found:#?}"
                );
            }
        }
    }

    #[test]
    fn a_tagged_command_carries_the_nonce_through_env_i() {
        let dir = tempfile::tempdir().unwrap();
        let launcher = Launcher::recorded(dir.path().join("records"), Method::Rlimit);
        let launch = launcher.start("step", &[dir.path()]).unwrap();
        let nonce = launch.nonce().unwrap().to_owned();
        assert!(container::valid_nonce(&nonce));
        let mut env_i = Command::new("/usr/bin/env");
        env_i.args(["-i", "PATH=/bin", "/bin/sh", "-c", "true"]);
        set_up(&mut env_i, dir.path());
        let copied = copy(&env_i);
        assert_eq!(copied.get_program(), env_i.get_program());
        assert!(copied.get_args().eq(env_i.get_args()));
        assert_set_up(&copied, dir.path());
        let tagged = launch.tag(&env_i);
        let args: Vec<_> = tagged
            .get_args()
            .map(|a| a.to_str().unwrap().to_owned())
            .collect();
        assert_eq!(args[..2], ["-i".to_owned(), format!("{NONCE_ENV}={nonce}")]);
        assert_eq!(args[2..], ["PATH=/bin", "/bin/sh", "-c", "true"]);
        assert_set_up(&tagged, dir.path());
        assert_eq!(change(&tagged, NONCE_ENV), Some(Some(nonce.as_str())));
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
        let unrecorded = Launcher::unrecorded().start("git", &[]).unwrap();
        assert_eq!(unrecorded.nonce(), None);
        assert!(
            unrecorded
                .tag(&Command::new("git"))
                .get_envs()
                .next()
                .is_none()
        );
    }

    #[test]
    fn stop_and_limit_reasons_are_appended_to_the_step_log() {
        use std::io::{Read, Seek, Write};
        fn run_case(
            child_out: &[u8],
            budget: u64,
            spec: CapSpec,
            status: i32,
            cap_json: &str,
        ) -> (StepRun, String) {
            let mut output = StepLog {
                file: tempfile::tempfile().unwrap(),
                remaining: budget,
                written: 0,
                incomplete: false,
                last_byte: None,
            };
            output.write_all(child_out).unwrap();
            let mut run = StepRun {
                cap: Some(spec.mem_bytes),
                ..StepRun::default()
            };
            let reply = cap_output(cap_json.as_bytes(), &mut output).unwrap();
            apply_reply(&mut run, status, reply).unwrap();
            record_stop_reason(&mut run, &spec, &mut output);
            run.output_incomplete = output.incomplete;
            output.file.rewind().unwrap();
            let mut text = String::new();
            output.file.read_to_string(&mut text).unwrap();
            (run, text)
        }

        // Time limit reached after partial output without a trailing newline.
        let time_spec = CapSpec::new(2 << 30).with_time(Duration::from_secs(1200));
        let time_json = "{\"cap\":\"result\",\"status\":143,\"command_status\":143,\
            \"memory_limit\":false,\"time_limit\":true,\"stopped\":false,\"peak_bytes\":67108864}\n";
        let (run, log) = run_case(
            b"test suite::slow ... ",
            PIPED_LOG_BYTES,
            time_spec,
            143,
            time_json,
        );
        assert_eq!(run.limit, Some("time"));
        assert!(!run.stopped);
        assert_eq!(run.exit, Some(143));
        assert_eq!(run.parsed_bytes, Some(21));
        assert_eq!(
            log,
            "test suite::slow ... \n\
             hgl-ai tester: step stopped: reached its 20m time limit (exit 143)\n"
        );

        // Memory limit reached with peak usage recorded.
        let mem_spec = CapSpec::new(1 << 30);
        let mem_json = "{\"cap\":\"result\",\"status\":137,\"command_status\":137,\
            \"memory_limit\":true,\"time_limit\":false,\"stopped\":false,\
            \"peak_bytes\":1073741824}\n";
        let (run, log) = run_case(
            b"running memory test\n",
            PIPED_LOG_BYTES,
            mem_spec,
            137,
            mem_json,
        );
        assert_eq!(run.limit, Some("memory"));
        assert!(!run.stopped);
        assert_eq!(run.exit, Some(137));
        assert_eq!(run.parsed_bytes, Some(20));
        assert_eq!(
            log,
            "running memory test\n\
             hgl-ai tester: step stopped: reached its 1G memory cap (peak 1G, exit 137)\n"
        );

        // Cancelled while running (cap reports stopped).
        let stop_json = "{\"cap\":\"result\",\"status\":143,\"command_status\":143,\
            \"memory_limit\":false,\"time_limit\":false,\"stopped\":true}\n";
        let (run, log) = run_case(b"running test\n", PIPED_LOG_BYTES, mem_spec, 143, stop_json);
        assert!(run.stopped);
        assert_eq!(run.limit, None);
        assert_eq!(run.exit, Some(143));
        assert_eq!(run.parsed_bytes, Some(13));
        assert_eq!(
            log,
            "running test\n\
             hgl-ai tester: step stopped: cancelled (exit 143)\n"
        );

        // Cancelled before launch leaves no leading blank line.
        let mut output = StepLog {
            file: tempfile::tempfile().unwrap(),
            remaining: PIPED_LOG_BYTES,
            written: 0,
            incomplete: false,
            last_byte: None,
        };
        let mut pre_cancel = StepRun {
            stopped: true,
            ..StepRun::default()
        };
        record_stop_reason(&mut pre_cancel, &mem_spec, &mut output);
        assert_eq!(pre_cancel.parsed_bytes, Some(0));
        output.file.rewind().unwrap();
        let mut text = String::new();
        output.file.read_to_string(&mut text).unwrap();
        assert_eq!(text, "hgl-ai tester: step stopped: cancelled\n");

        // Normal exits append nothing and leave parsed_bytes unset.
        for status in [0, 1] {
            let ok_json = format!(
                "{{\"cap\":\"result\",\"status\":{status},\"command_status\":{status},\
                 \"memory_limit\":false,\"time_limit\":false,\"stopped\":false}}\n"
            );
            let (run, log) = run_case(b"done\n", PIPED_LOG_BYTES, mem_spec, status, &ok_json);
            assert_eq!(run.exit, Some(status));
            assert_eq!(run.parsed_bytes, None);
            assert_eq!(log, "done\n");
        }

        // Exhausted log budget still retains the stop diagnostic.
        let short_spec = CapSpec::new(1 << 30).with_time(Duration::from_secs(10));
        let (run, log) = run_case(b"abcdef", 4, short_spec, 143, time_json);
        assert!(run.output_incomplete);
        assert_eq!(run.parsed_bytes, Some(4));
        assert_eq!(
            log,
            "abcd\n\
             hgl-ai tester: step stopped: reached its 10s time limit (exit 143)\n"
        );

        // A failed diagnostic write propagates through the incomplete flag.
        let dir = tempfile::tempdir().unwrap();
        let ro_path = dir.path().join("readonly.log");
        std::fs::write(&ro_path, b"").unwrap();
        let mut ro_output = StepLog {
            file: std::fs::File::open(&ro_path).unwrap(),
            remaining: PIPED_LOG_BYTES,
            written: 0,
            incomplete: false,
            last_byte: None,
        };
        let mut timed_out = StepRun {
            limit: Some("time"),
            exit: Some(143),
            ..StepRun::default()
        };
        record_stop_reason(&mut timed_out, &time_spec, &mut ro_output);
        assert!(ro_output.incomplete);
        assert_eq!(timed_out.parsed_bytes, Some(0));

        // append_stop_reason adds a leading newline only when the file lacks one.
        let retained = dir.path().join("retained.log");
        std::fs::write(&retained, b"error: first").unwrap();
        append_stop_reason(&retained, &timed_out, &short_spec).unwrap();
        assert_eq!(
            std::fs::read_to_string(&retained).unwrap(),
            "error: first\n\
             hgl-ai tester: step stopped: reached its 10s time limit (exit 143)\n"
        );
    }

    #[test]
    fn partial_child_write_before_error_keeps_written_bytes_in_parsed_bytes() {
        use crate::parse::{Outcome, Reports, parse};
        use crate::recipe::ParserKind;
        use std::io::Write;

        struct PartialWriter {
            buf: Vec<u8>,
            limit: usize,
        }
        impl io::Write for PartialWriter {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                let room = self.limit.saturating_sub(self.buf.len());
                if room == 0 {
                    return Err(io::Error::from(io::ErrorKind::StorageFull));
                }
                let take = data.len().min(room);
                self.buf.extend_from_slice(&data[..take]);
                Ok(take)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let failure_line = b"test a ... FAILED\n";
        let mut output = StepLog {
            file: PartialWriter {
                buf: Vec::new(),
                limit: failure_line.len(),
            },
            remaining: PIPED_LOG_BYTES,
            written: 0,
            incomplete: false,
            last_byte: None,
        };
        output
            .write_all(b"test a ... FAILED\nmore output that fails")
            .unwrap();
        assert!(output.incomplete);
        assert_eq!(output.written, failure_line.len() as u64);
        assert_eq!(output.last_byte, Some(b'\n'));

        let spec = CapSpec::new(1 << 30).with_time(Duration::from_secs(60));
        let mut run = StepRun {
            limit: Some("time"),
            exit: Some(143),
            ..StepRun::default()
        };
        record_stop_reason(&mut run, &spec, &mut output);
        assert_eq!(run.parsed_bytes, Some(failure_line.len() as u64));
        let parsed = parse(
            ParserKind::Cargo,
            &output.file.buf[..run.parsed_bytes.unwrap() as usize],
            None,
            &Reports { files: vec![] },
        );
        assert_eq!(parsed.tests.len(), 1);
        assert_eq!(
            (parsed.tests[0].name.as_str(), parsed.tests[0].outcome),
            ("a", Outcome::Fail)
        );
    }

    #[test]
    fn stop_diagnostic_preserves_output_parser_compatibility() {
        use crate::parse::{Reports, parse};
        use crate::recipe::{ParserKind, Patterns};
        use std::io::{Read, Seek, Write};

        let spec = CapSpec::new(2 << 30).with_time(Duration::from_secs(300));
        let stopped_runs = [
            StepRun {
                limit: Some("time"),
                exit: Some(143),
                ..StepRun::default()
            },
            StepRun {
                limit: Some("memory"),
                peak: Some(2 << 30),
                exit: Some(137),
                ..StepRun::default()
            },
            StepRun {
                stopped: true,
                exit: Some(143),
                ..StepRun::default()
            },
        ];
        let append = |base: &[u8], run: &StepRun| -> (Vec<u8>, usize) {
            let mut output = StepLog {
                file: tempfile::tempfile().unwrap(),
                remaining: PIPED_LOG_BYTES,
                written: 0,
                incomplete: false,
                last_byte: None,
            };
            output.write_all(base).unwrap();
            let mut run = run.clone();
            record_stop_reason(&mut run, &spec, &mut output);
            output.file.rewind().unwrap();
            let mut bytes = Vec::new();
            output.file.read_to_end(&mut bytes).unwrap();
            let parsed_end = run.parsed_bytes.unwrap() as usize;
            (bytes, parsed_end)
        };
        let empty = Reports { files: vec![] };

        for run in &stopped_runs {
            // Cargo (including an open panic section cut off mid-output).
            for base in [
                &b"test a::passes ... ok\ntest a::fails ... FAILED\n"[..],
                &b"test a::passes ... ok\ntest a::fails ... FAILED"[..],
                &b"test a ... FAILED\n---- a stdout ----\n\
                   thread 'a' panicked at src/lib.rs:3:5:\nboom\n"[..],
            ] {
                let (with_diag, end) = append(base, run);
                assert!(with_diag.len() > end);
                let before = parse(ParserKind::Cargo, base, None, &empty);
                let after = parse(ParserKind::Cargo, &with_diag[..end], None, &empty);
                assert_eq!(after, before);
                assert!(after.errors.is_empty() && after.warnings.is_empty());
            }

            // CTest preserves exact byte ranges as well as names, outcomes, and messages.
            let ctest = b"\
1/2 Test #1: alpha ....................   Passed    0.01 sec
2/2 Test #2: beta .....................***Failed    0.02 sec
";
            let (with_diag, end) = append(ctest, run);
            let before = parse(ParserKind::Ctest, ctest, None, &empty);
            let after = parse(ParserKind::Ctest, &with_diag[..end], None, &empty);
            assert_eq!(after, before);
            assert!(after.errors.is_empty() && after.warnings.is_empty());

            // JUnit and Catch2 (complete inline XML and truncated inline XML).
            for kind in [ParserKind::Junit, ParserKind::Catch2] {
                let complete = b"<testsuite><testcase name=\"ok\"/>\
                    <testcase name=\"bad\"><failure message=\"boom\"/></testcase></testsuite>\n";
                let (with_diag, end) = append(complete, run);
                let before = parse(kind, complete, None, &empty);
                let after = parse(kind, &with_diag[..end], None, &empty);
                assert!(!after.incomplete_xml);
                assert_eq!(after, before);

                let cut = b"<testsuite><testcase name=\"ok\"/><testcase name=\"cut\"";
                let (with_diag, end) = append(cut, run);
                let before = parse(kind, cut, None, &empty);
                let after = parse(kind, &with_diag[..end], None, &empty);
                assert!(after.incomplete_xml);
                assert_eq!(after, before);
            }

            // HglTest, open pytest failure sections, and Lines with custom error patterns.
            let hgl = b"passed executable a\nFAILED rejection b\n    detail\n";
            let (with_diag, end) = append(hgl, run);
            assert_eq!(
                parse(ParserKind::HglTest, &with_diag[..end], None, &empty),
                parse(ParserKind::HglTest, hgl, None, &empty)
            );
            let pytest = b"=== FAILURES ===\n___ test_x ___\nassert 1 == 2\n";
            let (with_diag, end) = append(pytest, run);
            assert_eq!(
                crate::parse::failed_tests(&with_diag[..end], 1),
                crate::parse::failed_tests(pytest, 1)
            );
            let custom = Patterns {
                error: vec!["time limit|memory cap|cancelled".into()],
                warning: vec![],
            };
            let (with_diag, end) = append(b"", run);
            let parsed = parse(ParserKind::Lines, &with_diag[..end], Some(&custom), &empty);
            assert!(parsed.errors.is_empty(), "{parsed:?}");
            for kind in [
                ParserKind::Lines,
                ParserKind::Gcc,
                ParserKind::Clang,
                ParserKind::Msvc,
            ] {
                let (with_diag, end) = append(b"step output\n", run);
                let parsed = parse(kind, &with_diag[..end], None, &empty);
                assert!(parsed.errors.is_empty(), "{kind:?}: {parsed:?}");
                assert!(parsed.warnings.is_empty(), "{kind:?}: {parsed:?}");
            }
        }
    }
}
