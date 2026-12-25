pub mod packed;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::{Duration, Instant};

use crate::cap::{CapSpec, Method};
use crate::container::{self, NONCE_ENV};

use super::record::{Container, Held, Record, Records};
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

/// The most bytes of a piped child's output kept in its log.
pub(crate) const PIPED_LOG_BYTES: u64 = 64 << 20;

/// Starts a lane's children; see the module documentation.
#[derive(Clone, Default)]
pub struct Launcher {
    #[cfg(all(test, feature = "integration"))]
    pub(crate) before_result: Option<ResultProbe>,
    /// Directories outside the workspace where a test's script marks its attempts.
    #[cfg(all(test, feature = "integration"))]
    pub(crate) marks: Vec<PathBuf>,
    fenced: Arc<std::sync::atomic::AtomicBool>,
    recorder: Option<Arc<Recorder>>,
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
        use std::io::Write;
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
type ResultProbe = Arc<dyn Fn(&std::fs::File) + Send + Sync>;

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
    fenced: Arc<std::sync::atomic::AtomicBool>,
    recorded: Option<(Held, Method)>,
    roots: Vec<PathBuf>,
    /// Directories that the command may read and not write.
    pub(super) readable: Vec<PathBuf>,
    /// The one directory below which the command may have named Unix sockets.
    pub(super) sockets: Option<PathBuf>,
    /// The command may open a pseudo-terminal.
    pub(super) terminal: bool,
    diagnostics: Option<PathBuf>,
    pub(super) registration: Option<crate::driver::SliceRegistration>,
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
            #[cfg(all(test, feature = "integration"))]
            before_result: None,
            #[cfg(all(test, feature = "integration"))]
            marks: Vec::new(),
            fenced: Default::default(),
            recorder: Some(Arc::new(Recorder {
                records: Records::new(dir),
                method,
            })),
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
        self.fenced.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Record a command that is about to start: `what` it is and everything it may write.
    pub fn start(&self, what: &str, roots: &[&Path]) -> io::Result<Launch> {
        if self.fenced() {
            return Err(io::Error::other(RECOVERY));
        }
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
            sockets: None,
            terminal: false,
            diagnostics: None,
            registration: None,
        })
    }
    /// A session around cap cannot prove anything about its inner command.
    /// Wait for cap itself to finish draining descendants. Retain unknown
    /// records and their tree claims, including legacy outer sessions.
    pub fn take_over(&self) -> io::Result<Survey> {
        let Some(r) = &self.recorder else {
            return Ok(Survey::default());
        };
        let mut s = Survey::default();
        for dead in r.records.dead()? {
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
                    let path = r.records.dir().join(format!("{}.cap", record.nonce));
                    let proven = (|| -> io::Result<bool> {
                        let file = std::fs::File::open(path)?;
                        if let Container::Cap { pid, leader } = &record.container
                            && let Ok(process) = crate::procs::Process::open(*pid)
                            && process.start_token().ok() == Some(*leader)
                            && process.signal(libc::SIGTERM).is_ok()
                        {
                            s.killed += 1;
                        }
                        // stderr holds this flock from before exec until cap exits.
                        if file.try_lock().is_err() {
                            tracing::warn!(record = %nonce, "the start waits for the cap of a \
                                former tester to end; `hgl-ai restart HOST` of this host ends it");
                            file.lock()?;
                        }
                        if record.container == Container::CapSetup {
                            // The supervisor exited without authorization to run
                            // the test. A setup refusal has no cap result line.
                            return Ok(true);
                        }
                        if record.container == Container::Gate
                            && file.metadata()?.len() == NO_START.len() as u64
                        {
                            use std::io::Read;
                            let mut bytes = [0; NO_START.len()];
                            (&file).read_exact(&mut bytes)?;
                            return Ok(bytes == *NO_START);
                        }
                        Ok(matches!(
                            cap_output(file, Box::new(io::sink()))?,
                            CapReply::Result(_)
                        ))
                    })();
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
        s.live = r.records.live()?;
        self.fenced.store(
            !s.unproven.is_empty() || s.live != 0,
            std::sync::atomic::Ordering::Release,
        );
        Ok(s)
    }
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
        c
    }

    /// Test stdout and stderr share one pipe. A supervisor thread
    /// copies at most 64 MiB of it into `log`. The child never has a descriptor of the
    /// log file, which it could seek, truncate or keep after the build. The copier has
    /// ended and released `log` before this returns, even if a descendant holds the pipe.
    pub fn run_piped(self, cmd: &Command, spec: CapSpec, log: &Path, cancel: &Cancel) -> StepRun {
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
        let mut r = self.capped(cmd, spec, &mut output, cancel, r);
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
        let started = Instant::now();
        let result = (|| -> io::Result<()> {
            // A private descriptor for cap only. The trusted redirect above
            // closes it before invoking the test, even through env -i.
            let evidence = if let Some((held, _)) = &self.recorded {
                std::fs::File::create_new(held.evidence())?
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
                && ready == *b"R"
                && rustix::fs::fcntl_setfl(&reader, rustix::fs::OFlags::NONBLOCK).is_ok()
            {
                self.start_command(child.id(), leader, &mut input, cancel)
                    .unwrap_or_else(|e| {
                        r.error = Some(e.to_string());
                        None
                    })
            } else {
                None
            };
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
                    Some(Refused { why, absent }) => {
                        r.absent = absent;
                        let why = crate::redact::single_line(&why, 240);
                        format!("test command could not start: {why}")
                    }
                    None => "test command could not start or report its exit".into(),
                });
            }
            if complete && let Some((held, _)) = self.recorded.take() {
                held.remove()?;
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
            if cancel.is_cancelled() {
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
        input: &mut std::process::ChildStdin,
        cancel: &Cancel,
    ) -> io::Result<Option<(SignalTarget, super::Hook)>> {
        use std::io::Write;
        cancel.launch(|| {
            let pid = Arc::new(std::sync::Mutex::new(Some(child)));
            let active = pid.clone();
            if let Some((held, _)) = &mut self.recorded {
                held.set_container(Container::Cap { pid: child, leader })?;
            }
            input.write_all(b"run\n")?;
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
            self.fenced
                .store(true, std::sync::atomic::Ordering::Release);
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
    /// `run` names what the pack does not have.
    absent: bool,
}
#[derive(serde::Deserialize)]
struct Outcome {
    #[serde(skip)]
    packed_exit: Option<i32>,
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

/// Diagnostic line appended to a step's log when the tester stops it or cap
/// cuts it short on a resource limit.
fn stop_diagnostic(r: &StepRun, spec: &CapSpec) -> Option<String> {
    let reason = match r.limit {
        Some("memory") => {
            let cap = crate::cap::format_size(spec.mem_bytes);
            format!("reached its {cap} memory cap")
        }
        Some("time") => match spec.time {
            Some(time) => {
                let limit = crate::cap::format_duration(time);
                format!("reached its {limit} time limit")
            }
            None => "reached its time limit".into(),
        },
        Some(other) => format!("reached its {other} limit"),
        None if r.stopped => "cancelled".into(),
        None => return None,
    };
    let mut details = Vec::new();
    if r.limit == Some("memory")
        && let Some(peak) = r.peak
    {
        details.push(format!("peak {}", crate::cap::format_size(peak)));
    }
    if let Some(exit) = r.exit {
        details.push(format!("exit {exit}"));
    }
    if details.is_empty() {
        Some(format!("hgl-ai tester: step stopped: {reason}"))
    } else {
        let details = details.join(", ");
        Some(format!("hgl-ai tester: step stopped: {reason} ({details})"))
    }
}

fn record_stop_reason<W: io::Write>(r: &mut StepRun, spec: &CapSpec, output: &mut StepLog<W>) {
    if let Some(line) = stop_diagnostic(r, spec) {
        r.parsed_bytes = Some(output.written);
        output.append_line(&line);
    }
}

/// Append the stop or resource-limit diagnostic to an existing step log file
/// (creating it if absent) without disturbing earlier byte ranges.
pub(crate) fn append_stop_reason(path: &Path, r: &StepRun, spec: &CapSpec) -> io::Result<()> {
    use std::io::{Read, Seek, SeekFrom, Write};
    let Some(line) = stop_diagnostic(r, spec) else {
        return Ok(());
    };
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .open(path)?;
    let len = file.metadata()?.len();
    let needs_newline = if len > 0 {
        file.seek(SeekFrom::End(-1))?;
        let mut last = [0u8; 1];
        file.read_exact(&mut last)?;
        last[0] != b'\n'
    } else {
        false
    };
    let prefix = if needs_newline { "\n" } else { "" };
    file.write_all(format!("{prefix}{line}\n").as_bytes())
}

fn cap_output(mut reader: impl io::Read, mut dest: impl io::Write) -> io::Result<CapReply> {
    let mut bytes = [0; 8192];
    let mut line = Vec::new();
    let mut result: Option<Outcome> = None;
    let mut packed_exit = None;
    let mut packed_refused = None;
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
                if !long_line && let Some(code) = line.strip_prefix(packed::EXIT.as_bytes()) {
                    packed_exit = std::str::from_utf8(code).ok().and_then(|s| s.parse().ok());
                } else if !long_line
                    && let Some((why, absent)) = [(packed::REFUSED, false), (packed::ABSENT, true)]
                        .into_iter()
                        .find_map(|(mark, absent)| {
                            Some((line.strip_prefix(mark.as_bytes())?, absent))
                        })
                {
                    let why = String::from_utf8_lossy(why).into_owned();
                    packed_refused = Some(Refused { why, absent });
                } else if !long_line
                    && let Ok(value) = serde_json::from_slice::<serde_json::Value>(&line)
                    && value["cap"] == "result"
                {
                    result = serde_json::from_value(value).ok();
                    if let Some(out) = &mut result {
                        out.packed_exit = packed_exit;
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

    #[cfg(feature = "integration")]
    #[test]
    fn cancellation_after_gate_permit_waits_for_cap_before_releasing_the_lane() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let program = root.join("probe");
        std::fs::write(&program, b"#!/bin/sh\ntouch ran\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let cmd = packed::command(root, "./probe", &Default::default()).unwrap();
        let launcher = Launcher::recorded(root.join("records"), Method::Rlimit);
        let mut launch = launcher.start("step", &[root]).unwrap();
        launch.packed = true;
        let cancel = Cancel::default();
        let stop = cancel.clone();
        launch.before_permit = Some(Box::new(|child| {
            // SAFETY: this is the unreaped gate, blocked before its first read.
            let pid = child.id() as i32;
            let mut status = 0;
            unsafe {
                assert_eq!(libc::kill(pid, libc::SIGSTOP), 0);
                assert_eq!(libc::waitpid(pid, &mut status, libc::WUNTRACED), pid);
            }
            assert!(libc::WIFSTOPPED(status));
        }));
        launch.after_permit = Some(Box::new(move |child| {
            stop.cancel();
            // SAFETY: the same stopped gate is still our child.
            assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGCONT) }, 0);
        }));
        let log = root.join("log");
        let result = launch.run_piped(&cmd, CapSpec::new(1 << 30), &log, &cancel);
        assert!(result.stopped && result.launched.is_none(), "{result:?}");
        assert!(!root.join("ran").exists());
        assert!(!launcher.fenced());
        assert_eq!(launcher.take_over().unwrap(), Survey::default());
        let mut next = launcher.start("step", &[root]).unwrap();
        next.packed = true;
        let result = next.run_piped(&cmd, CapSpec::new(1 << 30), &log, &Cancel::default());
        assert_eq!(result.exit, Some(0), "{result:?}");
        assert!(root.join("ran").exists());
        assert!(std::fs::read(log).unwrap().is_empty());
    }

    #[cfg(feature = "integration")]
    #[test]
    fn a_step_counts_no_cpu_time_of_a_step_beside_it() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        use std::io::{Read, Write};
        // The idle step holds a pipe open from before the busy one starts
        // until after it has ended. The test holds both pipes at both ends,
        // so no open waits, and a line on drop frees whoever still reads.
        struct Line(std::fs::File);
        impl Drop for Line {
            fn drop(&mut self) {
                let _ = self.0.write_all(b"\n");
            }
        }
        let pipe = |name: &str| {
            let path = root.join(name);
            let raw = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
            // SAFETY: a NUL-terminated path in this test's directory.
            assert_eq!(unsafe { libc::mkfifo(raw.as_ptr(), 0o600) }, 0);
            let mut both = std::fs::OpenOptions::new();
            both.read(true).write(true).open(path).unwrap()
        };
        let (mut begun, end) = (pipe("begun"), pipe("end"));
        let program = |name: &str, body: &str| {
            let path = root.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            packed::command(root, &format!("./{name}"), &Default::default()).unwrap()
        };
        let idle = program("idle", "echo >begun; read -r line <end");
        let busy = program("busy", "i=0; while [ $i -lt 800000 ]; do i=$((i+1)); done");
        let launcher = Launcher::recorded(root.join("records"), Method::Rlimit);
        let run = |name: &str, cmd: &Command| {
            let mut launch = launcher.start(name, &[root]).unwrap();
            launch.packed = true;
            let log = root.join(format!("{name}.log"));
            let r = launch.run_piped(cmd, CapSpec::new(1 << 30), &log, &Cancel::default());
            assert_eq!(r.exit, Some(0), "{r:?}");
            r.cpu.unwrap()
        };
        let (idle, busy) = std::thread::scope(|s| {
            // One that never began wakes this test when it ends.
            let ended = Line(begun.try_clone().unwrap());
            let idle = s.spawn(|| {
                let _ended = ended;
                run("idle", &idle)
            });
            // `end` itself stays open until both are over: the line waits in
            // it for an idle step that has not opened it yet.
            let end = Line(end.try_clone().unwrap());
            begun.read_exact(&mut [0]).unwrap();
            let busy = run("busy", &busy);
            drop(end);
            (idle.join().unwrap(), busy)
        });
        assert!(idle < busy / 2, "idle {idle:?}, busy {busy:?}");
    }

    #[cfg(feature = "integration")]
    #[test]
    fn cancelled_or_broken_gate_is_reaped_without_fencing_the_lane() {
        for broken in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let launcher = Launcher::recorded(dir.path().join("records"), Method::Rlimit);
            let mut launch = launcher.start("step", &[dir.path()]).unwrap();
            let cancel = Cancel::default();
            let stop = cancel.clone();
            launch.before_permit = Some(Box::new(move |child| {
                if broken {
                    // SAFETY: the gate is our own unreaped child.
                    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
                    wait_for_exit(child).unwrap();
                } else {
                    stop.cancel();
                }
            }));
            let result = launch.run_piped(
                &Command::new("/bin/false"),
                CapSpec::new(1 << 30),
                &dir.path().join("log"),
                &cancel,
            );
            assert!(result.launched.is_none(), "{result:?}");
            assert_eq!(result.stopped, !broken);
            assert_eq!(result.error.is_some(), broken);
            assert!(!launcher.fenced());
            assert_eq!(launcher.take_over().unwrap(), Survey::default());
            assert!(launcher.start("step", &[]).is_ok());
        }
    }

    #[cfg(feature = "integration")]
    #[test]
    fn cancellation_after_forwarding_preserves_the_result_for_takeover() {
        use std::io::{Read, Write};
        let dir = tempfile::tempdir().unwrap();
        let launcher = Launcher::recorded(dir.path().join("records"), Method::Rlimit);
        let mut launch = launcher.start("step", &[dir.path()]).unwrap();
        let cancel = Cancel::default();
        let proof =
            std::fs::File::create_new(launch.recorded.as_ref().unwrap().0.evidence()).unwrap();
        proof.lock().unwrap();
        // Model cap after it has restored the disposition inherited across
        // exec. Hold publication until the real cancellation hook has fired.
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", r#"
            printf R
            IFS= read -r run && test "$run" = run || exit 1
            printf D
            IFS= read -r publish || exit 1
            echo '{"cap":"result","status":0,"command_status":0,"memory_limit":false,"time_limit":false,"stopped":false}' >&2
        "#]);
        let mut child = start_child(
            gate(&cmd)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(proof),
        )
        .unwrap();
        let leader = launch.permit_gate(&mut child, &cancel).unwrap().unwrap();
        let mut input = child.stdin.take().unwrap();
        let mut output = child.stdout.take().unwrap();
        let mut ack = [0];
        output.read_exact(&mut ack).unwrap();
        assert_eq!(ack, *b"R");
        let (pid, _hook) = launch
            .start_command(child.id(), leader, &mut input, &cancel)
            .unwrap()
            .unwrap();
        output.read_exact(&mut ack).unwrap();
        assert_eq!(ack, *b"D");
        cancel.cancel();
        input.write_all(b"publish\n").unwrap();
        wait_for_exit(&child).unwrap();
        *pid.lock().unwrap() = None;
        assert!(child.wait().unwrap().success());
        drop(launch.recorded.take());
        let survey = launcher.take_over().unwrap();
        assert_eq!(survey.proven, 1, "{survey:?}");
        assert!(!launcher.fenced());
    }

    #[cfg(feature = "integration")]
    #[test]
    fn cap_setup_refusal_does_not_fence_the_next_launch() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let launcher = Launcher::recorded(root.join("records"), Method::Rlimit);
        // A regular file is an invalid writable grant. Cap exits 1 before
        // the inner helper can acknowledge readiness.
        let invalid = root.join("file");
        std::fs::write(&invalid, []).unwrap();
        let run = |grant: &Path| {
            launcher.start("step", &[grant]).unwrap().run_piped(
                Command::new("/bin/sh").args(["-c", "exit 0"]),
                CapSpec::new(1 << 30),
                &root.join("log"),
                &Cancel::default(),
            )
        };
        let result = run(&invalid);
        assert!(
            result.launched.is_none() && result.exit.is_none(),
            "{result:?}"
        );
        assert!(
            result
                .error
                .as_deref()
                .is_some_and(|e| e.contains("directory")),
            "{result:?}"
        );
        assert!(!launcher.fenced());
        assert_eq!(launcher.take_over().unwrap(), Survey::default());
        let next = run(&root);
        assert_eq!(next.exit, Some(0), "{next:?}");
    }

    #[cfg(feature = "integration")]
    #[test]
    fn takeover_recognizes_a_refusal_before_the_run_permit() {
        let dir = tempfile::tempdir().unwrap();
        let records = dir.path().join("records");
        let launcher = Launcher::recorded(records.clone(), Method::Rlimit);
        let mut launch = launcher.start("step", &[dir.path()]).unwrap();
        let path = launch.recorded.as_ref().unwrap().0.evidence();
        let proof = std::fs::File::create_new(&path).unwrap();
        proof.lock().unwrap();
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "echo 'cap: setup refused' >&2; exit 1"]);
        let mut child = start_child(gate(&cmd).stdin(Stdio::piped()).stderr(proof)).unwrap();
        launch
            .permit_gate(&mut child, &Cancel::default())
            .unwrap()
            .unwrap();
        drop(launch.recorded.take()); // owner lost before reading the refusal
        drop(child.stdin.take());
        let restart = Launcher::recorded(records, Method::Rlimit);
        let survey = restart.take_over().unwrap();
        assert_eq!(child.wait().unwrap().code(), Some(1));
        assert_eq!(survey.proven, 1, "{survey:?}");
        assert!(!path.exists());
        assert!(!restart.fenced());
        assert!(restart.start("step", &[]).is_ok());
    }

    #[cfg(feature = "integration")]
    #[test]
    fn gate_proves_owner_loss_before_permit() {
        let dir = tempfile::tempdir().unwrap();
        let launcher = Launcher::recorded(dir.path().join("records"), Method::Rlimit);
        let mut launch = launcher.start("step", &[dir.path()]).unwrap();
        let (mut held, _) = launch.recorded.take().unwrap();
        let proof = std::fs::File::create_new(held.evidence()).unwrap();
        proof.lock().unwrap();
        let mut child = start_child(
            gate(&Command::new("/bin/false"))
                .stdin(Stdio::piped())
                .stderr(proof),
        )
        .unwrap();
        held.set_container(Container::Gate).unwrap();
        drop(held);
        drop(child.stdin.take());
        let survey = launcher.take_over().unwrap();
        assert_eq!(child.wait().unwrap().code(), Some(125));
        assert_eq!(survey.proven, 1, "{survey:?}");
        assert!(!launcher.fenced());
    }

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

    // Installed boundary probe. The ordinary gate plays cap from the unit fixture.
    #[cfg(feature = "integration")]
    #[test]
    fn installed_cap_drains_the_inner_command_after_owner_loss() {
        use std::io::BufRead;
        let Some(program) = std::env::var_os("HGL_AI_TEST_CAP") else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let launcher = Launcher::recorded(dir.path().join("records"), Method::Rlimit);
        let mut launch = launcher.start("step", &[dir.path()]).unwrap();
        let path = launch.recorded.as_ref().unwrap().0.evidence();
        let proof = std::fs::File::create_new(&path).unwrap();
        proof.lock().unwrap();
        let mut command = cap_command(program);
        // The read holds the inner session until takeover. With no
        // nonce on the command, sweeping carriers cannot pass this.
        command
            .args(["1G", "--profile", PROFILE, "--writable"])
            .arg(dir.path())
            .args([
                "--",
                "/bin/sh",
                "-c",
                r#"exec 2>&1; echo "$$"; read -r line"#,
            ]);
        // Verify that cap still forwards TERM while supervising a live child
        // when the production gate supplied SIG_IGN on entry.
        let mut child = start_child(
            gate(&command)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(proof),
        )
        .unwrap();
        let leader = launch
            .permit_gate(&mut child, &Cancel::default())
            .unwrap()
            .unwrap();
        let (mut held, _) = launch.recorded.take().unwrap();
        let mut ready = std::io::BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        ready.read_line(&mut line).unwrap();
        let pid = line.trim().parse::<u32>().unwrap();
        assert_ne!(pid, child.id());
        held.set_container(Container::Cap {
            pid: child.id(),
            leader,
        })
        .unwrap();
        drop(held); // owner lost without normal cleanup
        let survey = launcher.take_over().unwrap();
        let status = child.wait().unwrap();
        assert!(!status.success());
        assert_eq!(survey.proven, 1, "{survey:?}");
        assert!(!path.exists());
        assert!(
            !crate::procs::list()
                .iter()
                .any(|p| p.pid == pid && !p.zombie)
        );
    }

    #[cfg(feature = "integration")]
    #[test]
    fn packed_entry_points_distinguish_spawn_errors_after_unpack_from_child_exits() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let launcher = Launcher::recorded(root.join("records"), Method::Rlimit);
        std::fs::create_dir_all(root.join("units/demo/tests")).unwrap();
        std::fs::create_dir(root.join("artifacts")).unwrap();
        for (name, text) in [
            ("broken", "#!/no/such/interpreter\n"),
            ("exit", "#!/bin/sh\nexit \"$1\"\n"),
        ] {
            let path = root.join("units/demo/tests").join(name);
            std::fs::write(&path, text).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let run = |script: &str| {
            let cmd = packed::command(root, script, &Default::default()).unwrap();
            let mut launch = launcher.start("step", &[root]).unwrap();
            launch.packed = true;
            launch.run_piped(
                &cmd,
                CapSpec::new(1 << 30),
                &root.join("log"),
                &Cancel::default(),
            )
        };
        for code in [125, 126, 127] {
            let result = run(&format!("units/demo/tests/exit {code}"));
            assert_eq!(result.exit, Some(code), "{result:?}");
            assert!(result.launched.is_some());
        }
        let result = run("cd units && cd demo && tests/exit 3");
        assert_eq!(result.exit, Some(3), "{result:?}");
        // One name can still be a link that leads out of the workspace.
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir(outside.path().join("tests")).unwrap();
        std::fs::copy(
            root.join("units/demo/tests/exit"),
            outside.path().join("tests/exit"),
        )
        .unwrap();
        let link = root.join("out");
        std::os::unix::fs::symlink(outside.path(), &link).unwrap();
        let result = run("cd out && tests/exit 0");
        assert!(
            result.exit.is_none() && result.error.is_some(),
            "{result:?}"
        );
        std::fs::remove_file(link).unwrap();
        let broken = run("units/demo/tests/broken");
        assert!(
            broken.launched.is_none() && broken.error.is_some(),
            "{broken:?}"
        );
        assert!(
            Command::new("/usr/bin/tar")
                .current_dir(root)
                .args(["-cf", "artifacts/tests.tar", "units"])
                .status()
                .unwrap()
                .success()
        );
        std::fs::rename(root.join("units"), root.join("original")).unwrap();
        let result =
            run("tar -xf artifacts/tests.tar && cd units/demo && tests/exit 0 && tests/broken");
        assert!(root.join("units/demo/tests/broken").is_file());
        assert!(
            result.launched.is_none() && result.exit.is_none() && result.error.is_some(),
            "{result:?}"
        );
    }

    #[cfg(feature = "integration")]
    #[test]
    fn test_output_is_a_bounded_pipe_even_for_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let launcher = Launcher::recorded(dir.path().join("records"), Method::Rlimit);
        use std::os::unix::fs::PermissionsExt;
        let program = dir.path().join("verbose");
        std::fs::write(
            &program,
            r#"#!/bin/sh
test -p /dev/fd/1 && test -p /dev/fd/2 || exit 12
dd if=/dev/zero bs=1048576 count="$1" >&2
"#,
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        for (remaining, count) in [(PIPED_LOG_BYTES, 65), (12345, 1), (0, 1)] {
            let mut launch = launcher.start("step", &[dir.path()]).unwrap();
            launch.packed = true;
            launch.log_budget = remaining;
            let cmd = packed::command(
                dir.path(),
                &format!("./verbose {count}"),
                &Default::default(),
            )
            .unwrap();
            let run = launch.run_piped(&cmd, CapSpec::new(1 << 30), &log, &Cancel::default());
            assert_eq!(run.exit, Some(0), "{run:?}");
            assert!(run.output_incomplete, "{run:?}");
            assert_eq!(log.metadata().unwrap().len(), remaining);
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

    #[cfg(target_os = "linux")]
    #[test]
    fn the_probe_for_scopes_never_waits_for_room_on_the_host() {
        let probe = probe();
        let pooled = probe.get_envs().find(|(k, _)| *k == POOLED_ENV).unwrap();
        assert_eq!(pooled.1.and_then(|v| v.to_str()), Some("1"));
        assert!(probe.get_args().any(|a| a == "/usr/bin/true"));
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
        let run = launcher.start("step", &[dir.path()]).unwrap().run_piped(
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

    #[cfg(feature = "integration")]
    #[test]
    fn dropping_a_launch_sweeps_its_recorded_session() {
        use std::os::unix::process::{CommandExt, ExitStatusExt};
        let dir = tempfile::tempdir().unwrap();
        let launcher = Launcher::recorded(dir.path().join("records"), Method::Rlimit);
        let mut launch = launcher.start("step", &[dir.path()]).unwrap();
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
        let mut child = start_child(&mut command).unwrap();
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
        let launch = launcher.start("step", &[dir.path()]).unwrap();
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

    #[cfg(feature = "integration")]
    #[test]
    fn run_piped_writes_stop_reason_to_step_log_on_cancel() {
        use std::io::{Read, Write};
        use std::os::unix::fs::PermissionsExt;
        struct Line(std::fs::File);
        impl Drop for Line {
            fn drop(&mut self) {
                let _ = self.0.write_all(b"\n");
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let pipe = |name: &str| {
            let path = root.join(name);
            let raw = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
            // SAFETY: a NUL-terminated path in this test's directory.
            assert_eq!(unsafe { libc::mkfifo(raw.as_ptr(), 0o600) }, 0);
            let mut both = std::fs::OpenOptions::new();
            both.read(true).write(true).open(path).unwrap()
        };
        let (mut begun, end) = (pipe("begun"), pipe("end"));
        let program = root.join("hold");
        std::fs::write(
            &program,
            "#!/bin/sh\nprintf 'partial line'\necho >begun\nread -r line <end\n",
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let cmd = packed::command(&root, "./hold", &Default::default()).unwrap();
        let launcher = Launcher::recorded(root.join("records"), Method::Rlimit);
        let mut launch = launcher.start("step", &[root.as_path()]).unwrap();
        launch.packed = true;
        let log = root.join("step.log");
        let cancel = Cancel::default();
        let result = std::thread::scope(|s| {
            let ended = Line(begun.try_clone().unwrap());
            let run = s.spawn(|| {
                let _ended = ended;
                launch.run_piped(&cmd, CapSpec::new(1 << 30), &log, &cancel)
            });
            let _end = Line(end);
            begun.read_exact(&mut [0]).unwrap();
            cancel.cancel();
            run.join().unwrap()
        });
        assert!(result.stopped, "{result:?}");
        assert_eq!(result.exit, Some(143), "{result:?}");
        let text = std::fs::read_to_string(&log).unwrap();
        let expected = "\nhgl-ai tester: step stopped: cancelled (exit 143)\n";
        assert!(text.starts_with("partial line"), "{text:?}");
        assert!(text.ends_with(expected), "{text:?}");

        let pre_log = root.join("pre.log");
        let pre_cancel = Cancel::default();
        pre_cancel.cancel();
        let mut launch = launcher.start("step", &[root.as_path()]).unwrap();
        launch.packed = true;
        let pre = launch.run_piped(&cmd, CapSpec::new(1 << 30), &pre_log, &pre_cancel);
        assert!(pre.stopped && pre.launched.is_none(), "{pre:?}");
        assert_eq!(
            std::fs::read_to_string(&pre_log).unwrap(),
            "hgl-ai tester: step stopped: cancelled\n"
        );
    }
}
