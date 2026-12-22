//! The one launcher of a local lane's children (docs/build.md §2b, BUILD-19). Every
//! process the local executor starts that can change the executor starts here: Git in
//! `prepare` and on the shared clone, the toolchain installer, the dependency fetch, a
//! recipe source's children and recipe steps. A test reads the executor's modules for
//! any other start (`direct_spawn_is_only_in_the_launcher`). `build shell` (BUILD-14) and
//! read-only probes are not builder commands and are not recorded. The local lane's
//! cleanup, cache eviction and kills are its own file system calls and signals, not
//! children: they end with the process.
//!
//! A recorded launcher ([`Launcher::recorded`], the builder service's lanes) writes a
//! [`Record`] before the command starts: its container, a nonce that is also in its
//! environment ([`NONCE_ENV`]), and its writable roots. Once the command has ended, what
//! is left in its container is signalled, and the record goes when the container is
//! empty. An unrecorded launcher (a foreground build, `build shell`'s checkout, tests)
//! starts the same commands with no record.

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use hgl_ai_cap::container::{self, NONCE_ENV};
use hgl_ai_cap::{CapCommand, CapSpec, Method};

use super::record::{Container, Held, Record, Records};
use super::{Cancel, StepRun};

#[cfg(target_os = "macos")]
pub(crate) mod profiles;

/// How long a recorded command's leftovers have between TERM and KILL.
const GRACE: Duration = Duration::from_secs(5);

/// The most bytes of a piped child's output kept in its log.
const PIPED_LOG_BYTES: u64 = 64 << 20;

/// A captured command's memory: Git's, with no time limit (as before it was recorded).
const CAPTURE_MEM: u64 = 8 << 30;

/// Starts a lane's children; see the module documentation.
#[derive(Clone, Default)]
pub struct Launcher {
    recorder: Option<Arc<Recorder>>,
}

struct Recorder {
    records: Records,
    method: Method,
}

/// One command about to start, recorded or not.
pub struct Launch {
    recorded: Option<(Held, Method)>,
    slice: Option<container::StepSlice>,
    #[cfg(target_os = "macos")]
    tree: Option<hgl_ai_cap::procs::macos::StepTree>,
    pub(crate) registration: Option<crate::driver::SliceRegistration>,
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
        Launcher {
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

    /// Record a command that is about to start: `what` it is and everything it may write.
    pub fn start(&self, what: &str, roots: &[&Path]) -> io::Result<Launch> {
        let Some(r) = &self.recorder else {
            return Ok(Launch {
                recorded: None,
                slice: None,
                #[cfg(target_os = "macos")]
                tree: None,
                registration: None,
            });
        };
        let nonce = new_nonce()?;
        let container = match r.method {
            // A step may start caps of its own, which join its slice; other commands
            // start none and take a scope, at the cost of one `systemd-run`.
            Method::Scope if what == "step" => Container::Slice {
                name: container::record_slice(&nonce),
            },
            Method::Scope => {
                let (unit, slice) = container::record_scope(&nonce);
                Container::Scope { unit, slice }
            }
            Method::Rlimit => Container::Session {
                sid: None,
                leader: None,
            },
        };
        let held = r.records.create(Record {
            nonce,
            what: what.to_owned(),
            owner: std::process::id(),
            container,
            roots: roots.iter().map(|p| p.display().to_string()).collect(),
        })?;
        Ok(Launch {
            recorded: Some((held, r.method)),
            slice: None,
            #[cfg(target_os = "macos")]
            tree: None,
            registration: None,
        })
    }

    /// Take over the commands of former holders, before anything is cleaned: kill what
    /// each record's container holds, then remove the records proven empty (a slice), and
    /// those that prove nothing (a session) after the kill. A slice that does not empty
    /// keeps its record for the next start. Records live processes hold are left alone.
    pub fn take_over(&self) -> io::Result<Survey> {
        let Some(r) = &self.recorder else {
            return Ok(Survey::default());
        };
        let mut s = Survey::default();
        for dead in r.records.dead()? {
            s.dead += 1;
            let Some(record) = dead.record.clone() else {
                s.unproven.push(None);
                dead.remove()?;
                continue;
            };
            match &record.container {
                Container::Slice { .. } | Container::Scope { .. } => {
                    let (slice, unit) = cgroup_of(&record.container);
                    // A command still starting is not in its cgroup yet: what carries its
                    // nonce goes first, so an absent cgroup proves it empty.
                    s.killed += container::kill_carriers(&record.nonce);
                    let members = container::members(slice, unit).map_or(0, |m| m.len());
                    let (empty, _) = container::empty(slice, unit, GRACE);
                    if unit.is_none() {
                        container::stop_slice(slice);
                    }
                    s.killed += members;
                    if empty {
                        if unit.is_none() {
                            container::clear_step_limit(slice);
                        }
                        s.proven += 1;
                        dead.remove()?;
                    } else {
                        tracing::warn!(what = %record.what, slice = %slice, "a former holder's command does not stop; its roots are replaced");
                        s.unproven.push(Some(record.roots.clone()));
                    }
                }
                #[cfg(target_os = "macos")]
                Container::Profile { sid, leader, .. } => {
                    let tree = dead.profile_tree()?;
                    s.killed += tree.recover(Some((*sid, *leader)))?;
                    s.proven += 1;
                    dead.remove()?;
                }
                Container::Session { sid, leader } => {
                    if let Some(sid) = sid {
                        let session = container::Session {
                            sid: *sid,
                            leader: *leader,
                            nonce: &record.nonce,
                        };
                        s.killed += container::empty_session(&session, GRACE);
                    }
                    s.unproven.push(Some(record.roots.clone()));
                    dead.remove()?;
                }
            }
        }
        s.live = r.records.live()?;
        Ok(s)
    }
}

/// The slice of a cgroup container, and its scope unless it is the slice itself.
fn cgroup_of(c: &Container) -> (&str, Option<&str>) {
    match c {
        Container::Slice { name } => (name, None),
        Container::Scope { unit, slice } => (slice, Some(unit)),
        #[cfg(target_os = "macos")]
        Container::Profile { .. } => ("", None),
        Container::Session { .. } => ("", None),
    }
}

/// 128 random bits, hexadecimal.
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

impl Launch {
    #[cfg(target_os = "macos")]
    pub fn track_profile(&mut self, run: &mut hgl_ai_seatbelt::Launch) -> io::Result<()> {
        let Some((held, Method::Rlimit)) = &self.recorded else {
            return Err(io::Error::other("step profile requires a recorded session"));
        };
        let tree = held.profile_tree()?;
        // Only metadata on this launch's lock. Never grant the JSON record.
        run.stdio_file(tree.marker())?;
        self.tree = Some(tree);
        Ok(())
    }

    pub fn limit_slice(&mut self, spec: &CapSpec) -> io::Result<()> {
        let Some(Container::Slice { name }) =
            self.recorded.as_ref().map(|(h, _)| &h.record().container)
        else {
            return Err(io::Error::other(
                "step admission requires a recorded cgroup slice",
            ));
        };
        self.slice = Some(container::StepSlice::limit(name, spec)?);
        Ok(())
    }

    /// The nonce in the command's environment, when recorded.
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
        self.capped(cmd, spec, file.into(), err.into(), cancel, r)
    }

    /// [`Launch::run`] for a child that must not hold the supervisor's log (hgl-ai#559
    /// A5): its stdout and stderr are the write ends of one pipe, and a supervisor thread
    /// copies at most 64 MiB of it into `log`. The child never has a descriptor of the
    /// log file, which it could seek, truncate or keep after the build. The copier has
    /// ended and released `log` before this returns, even if a descendant holds the pipe.
    pub fn run_piped(self, cmd: &Command, spec: CapSpec, log: &Path, cancel: &Cancel) -> StepRun {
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
        if let Err(e) = rustix::fs::fcntl_setfl(&reader, rustix::fs::OFlags::NONBLOCK) {
            r.error = Some(format!("a pipe for the fetch's output: {e}"));
            return r;
        }
        let err = match writer.try_clone() {
            Ok(w) => w,
            Err(e) => {
                r.error = Some(format!("a pipe for the fetch's output: {e}"));
                return r;
            }
        };
        let finish = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let copier = {
            let finish = finish.clone();
            std::thread::spawn(move || {
                let mut buf = vec![0u8; 64 << 10];
                let mut kept = 0u64;
                loop {
                    // Once the child has ended, a descendant flooding the pipe cannot
                    // keep the copier alive after the log's byte cap is reached.
                    if finish.load(std::sync::atomic::Ordering::Acquire) && kept >= PIPED_LOG_BYTES
                    {
                        break;
                    }
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            let room = PIPED_LOG_BYTES.saturating_sub(kept) as usize;
                            if room > 0 {
                                let _ = file.write_all(&buf[..n.min(room)]);
                                kept += n.min(room) as u64;
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            // Drain what is already available after the child ends, then
                            // release the log even if a descendant keeps the pipe open.
                            if finish.load(std::sync::atomic::Ordering::Acquire) {
                                break;
                            }
                            std::thread::park_timeout(Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
            })
        };
        // The CapCommand, and with it this process's copies of the write end, is consumed
        // by the spawn.
        let r = self.capped(cmd, spec, writer.into(), err.into(), cancel, r);
        finish.store(true, std::sync::atomic::Ordering::Release);
        copier.thread().unpark();
        let _ = copier.join();
        r
    }

    fn capped(
        mut self,
        cmd: &Command,
        spec: CapSpec,
        stdout: Stdio,
        stderr: Stdio,
        cancel: &Cancel,
        mut r: StepRun,
    ) -> StepRun {
        #[cfg(target_os = "macos")]
        let profiled = self.tree.is_some();
        #[cfg(not(target_os = "macos"))]
        let profiled = false;
        let before = (!profiled).then(children_cpu);
        let slice = self
            .slice
            .as_ref()
            .and_then(|_| self.nonce().map(container::record_slice));
        let ((child, started), _hook) = match cancel.launch(|| {
            self.spawn(cmd, spec, stdout, stderr).map(|child| {
                let stopper = child.stopper();
                ((child, Instant::now()), move || stopper.stop())
            })
        }) {
            Ok(Some(started)) => started,
            Ok(None) => {
                self.ended();
                r.stopped = true;
                return r;
            }
            Err(e) => {
                self.ended();
                r.error = Some(format!("starting the step: {e}"));
                return r;
            }
        };
        #[cfg(target_os = "macos")]
        let child = {
            let mut child = child;
            if let Some(tree) = self.tree.take() {
                child.track_step(tree);
            }
            child
        };
        r.launched = Some(started);
        if let Some(registration) = &self.registration {
            registration.started(slice);
        }
        #[cfg(target_os = "macos")]
        let waited = if profiled {
            // Keep ownership with the worker through handover. Its heartbeat
            // may already be gone when the watchdog loses visibility.
            let (held, _) = self.recorded.take().expect("profile record");
            let registration = self.registration.as_ref().expect("profile reservation");
            child
                .wait_profile(
                    || registration.census_figures(),
                    |gap| registration.census_lost(gap),
                    || registration.retire_profile(held.try_remove()),
                )
                .map(|(o, cpu)| {
                    r.cpu = Some(cpu);
                    o
                })
        } else {
            child.wait()
        };
        #[cfg(not(target_os = "macos"))]
        let waited = child.wait();
        match waited {
            Ok(o) => {
                if !o.started {
                    r.launched = None;
                }
                r.exit = Some(o.status);
                let (memory, peak) = o.step_memory(self.slice.as_ref(), spec.mem_bytes);
                r.peak = peak;
                r.stopped = o.stopped;
                match memory {
                    hgl_ai_cap::StepMemory::HostOom => {
                        r.error = Some(hgl_ai_proto::build::HOST_OOM.into())
                    }
                    hgl_ai_cap::StepMemory::Limit => r.limit = Some("memory"),
                    _ if o.time_limit => r.limit = Some("time"),
                    _ => {}
                }
                if !o.started && r.error.is_none() {
                    r.error = Some(o.report(&spec).join("; "));
                }
            }
            #[cfg(target_os = "macos")]
            Err(e) if profiled => {
                let registration = self.registration.as_ref().expect("profile reservation");
                r.unreachable = true;
                r.error = Some(registration.profile_failure(&e));
            }
            Err(e) => r.error = Some(format!("waiting for the step: {e}")),
        }
        self.ended();
        if let Some(before) = before {
            r.cpu = Some(children_cpu().saturating_sub(before));
        }
        r.wall = started.elapsed();
        r
    }

    /// A network fetch under a cache lock. Discard transport diagnostics
    /// (they can contain the remote URL) and keep no pipes to descendants.
    pub(super) fn fetch_git(self, cmd: &Command, remaining: Duration, cancel: &Cancel) -> StepRun {
        let spec = CapSpec::new(CAPTURE_MEM)
            .with_address_limit(false)
            .with_time(remaining.min(Duration::from_secs(30 * 60)));
        self.capped(
            cmd,
            spec,
            Stdio::null(),
            Stdio::null(),
            cancel,
            StepRun::default(),
        )
    }

    /// For small queries of job-controlled Git data. The child's cap does
    /// not cover the builder's buffer. Bound stdout and discard diagnostics.
    pub(super) fn capture_small_git(
        self,
        cmd: &Command,
        limit: u64,
        cancel: &Cancel,
    ) -> io::Result<String> {
        let (reader, writer) = io::pipe()?;
        let output = std::thread::spawn(move || small_output(reader, limit));
        let run = self.capped(
            cmd,
            CapSpec::new(CAPTURE_MEM).with_address_limit(false),
            writer.into(),
            Stdio::null(),
            cancel,
            StepRun::default(),
        );
        let text = output
            .join()
            .map_err(|_| io::Error::other("Git reader failed"))??;
        if run.stopped || run.exit != Some(0) || run.limit.is_some() || run.error.is_some() {
            return Err(io::Error::other("Git query failed"));
        }
        Ok(text)
    }

    /// Run `cmd` to its end with its stdout and stderr captured (Git).
    pub fn capture(mut self, cmd: &Command) -> io::Result<Output> {
        if self.recorded.is_none() {
            return busy_retry(|| {
                copy(cmd)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .output()
            });
        }
        let spec = CapSpec::new(CAPTURE_MEM).with_address_limit(false);
        let mut child = match self.spawn(cmd, spec, Stdio::piped(), Stdio::piped()) {
            Ok(c) => c,
            Err(e) => {
                self.ended();
                return Err(e);
            }
        };
        let read = |s: Option<Box<dyn io::Read + Send>>| {
            std::thread::spawn(move || {
                let mut out = Vec::new();
                if let Some(mut s) = s {
                    let _ = s.read_to_end(&mut out);
                }
                out
            })
        };
        let stdout = read(child.take_stdout().map(|s| Box::new(s) as _));
        let stderr = read(child.take_stderr().map(|s| Box::new(s) as _));
        let waited = child.wait();
        // Leftovers hold the pipes: they are signalled before the output is joined.
        self.ended();
        let o = waited?;
        let stdout = stdout.join().unwrap_or_default();
        let stderr = stderr.join().unwrap_or_default();
        // The launcher's failure, or a limit, is not the command's answer: a caller that
        // reads an exit code as a negative query must not see one (hgl-ai#778 r3 F4).
        let program = Path::new(cmd.get_program()).display().to_string();
        if !o.started {
            return Err(io::Error::other(format!(
                "{program} did not start: {}",
                o.report(&spec).join("; ")
            )));
        }
        if o.memory_limit || o.time_limit || o.stopped {
            let why = o.report(&spec);
            return Err(io::Error::other(format!(
                "{program} was stopped{}",
                if why.is_empty() {
                    String::new()
                } else {
                    format!(": {}", why.join("; "))
                }
            )));
        }
        // The status as an exit code: a signal's death is 128 and its number, as the cap
        // reports it.
        use std::os::unix::process::ExitStatusExt as _;
        let status = std::process::ExitStatus::from_raw((o.command_status & 0xff) << 8);
        Ok(Output {
            status,
            stdout,
            stderr,
        })
    }

    /// The container a recorded command runs in.
    fn contain(&self, cap: CapCommand) -> CapCommand {
        match &self.recorded {
            None => cap,
            Some((held, method)) => {
                let cap = cap.method(*method);
                match &held.record().container {
                    Container::Slice { name } => cap.container_slice(name.clone()),
                    Container::Scope { unit, slice } => {
                        cap.container_scope(unit.clone(), slice.clone())
                    }
                    #[cfg(target_os = "macos")]
                    Container::Profile { .. } => cap.container_session(),
                    Container::Session { .. } => cap.container_session(),
                }
            }
        }
    }

    /// Start `cmd`, tagged, in its container. A session's leader starts as a gate that
    /// waits on its stdin: its session and identity are recorded, whole, before the gate
    /// lets the command run, and a gate whose owner died first exits without running it
    /// (hgl-ai#778 r3 F3). Its stdin is then `/dev/null`, as every recorded command's.
    fn spawn(
        &mut self,
        cmd: &Command,
        spec: CapSpec,
        stdout: Stdio,
        stderr: Stdio,
    ) -> io::Result<hgl_ai_cap::CapChild> {
        let tagged = self.tag(cmd);
        let session = matches!(
            &self.recorded,
            Some((held, _)) if matches!(held.record().container, Container::Session { .. })
        );
        if !session {
            return self
                .contain(CapCommand::new(spec, &tagged))
                .stdin(Stdio::null())
                .stdout(stdout)
                .stderr(stderr)
                .spawn();
        }
        let (reader, mut writer) = std::io::pipe()?;
        let child = self
            .contain(CapCommand::new(spec, &gate(&tagged)))
            .stdin(reader)
            .stdout(stdout)
            .stderr(stderr)
            .spawn()?;
        let pid = child.id();
        let recorded = match &mut self.recorded {
            // The gate cannot have exited: it waits for this process. Without the
            // leader's start token the session could not be proven at a takeover (macOS
            // shows no nonce): the gate is not released (hgl-ai#778 r3 7180 F1).
            Some((held, _)) => leader_token(pid).and_then(|token| {
                #[cfg(target_os = "macos")]
                if self.tree.is_some() {
                    return held.set_container(Container::Profile {
                        sid: pid,
                        leader: token,
                        cap_bytes: spec.mem_bytes,
                    });
                }
                held.set_container(Container::Session {
                    sid: Some(pid),
                    leader: Some(token),
                })
            }),
            None => Ok(()),
        };
        let released = recorded.and_then(|()| {
            use std::io::Write as _;
            writer.write_all(b"go\n")
        });
        drop(writer);
        match released {
            Ok(()) => Ok(child),
            Err(e) => {
                // Not released: the gate reads end of file and exits.
                let _ = child.wait();
                Err(io::Error::other(format!(
                    "recording the command's session: {e}"
                )))
            }
        }
    }

    /// The command ended: signal what is left in its container, then remove the record
    /// once the container is empty. A slice that does not empty keeps its record, which
    /// a successor takes over.
    fn ended(&mut self) {
        let Some((held, _)) = self.recorded.take() else {
            return;
        };
        let record = held.record().clone();
        let removed = match (&record.container, self.slice.take()) {
            (_, Some(slice)) => {
                slice.reap(GRACE);
                held.remove()
            }
            (Container::Slice { .. } | Container::Scope { .. }, None) => {
                let (slice, unit) = cgroup_of(&record.container);
                let (empty, _) = container::empty(slice, unit, GRACE);
                if unit.is_none() {
                    // `systemd-run` made the step's slice; it is stopped with it.
                    container::stop_slice(slice);
                }
                if empty {
                    held.remove()
                } else {
                    tracing::warn!(what = %record.what, slice = %slice, "a command's leftovers do not stop; its record stays");
                    Ok(())
                }
            }
            #[cfg(target_os = "macos")]
            (Container::Profile { .. }, None) => held.remove(),
            (Container::Session { sid, leader }, None) => {
                if let Some(sid) = sid {
                    let session = container::Session {
                        sid: *sid,
                        leader: *leader,
                        nonce: &record.nonce,
                    };
                    container::empty_session(&session, GRACE);
                }
                held.remove()
            }
        };
        if let Err(e) = removed {
            tracing::warn!(what = %record.what, "removing a command's record: {e}");
        }
    }
}

impl Drop for Launch {
    fn drop(&mut self) {
        if let Some(slice) = self.slice.take() {
            slice.reap(GRACE);
        }
        // A launch that never started (an error before its spawn) leaves no record.
        if let Some((held, _)) = self.recorded.take()
            // An unwind after releasing a profile gate leaves the record
            // in place, just like daemon death.
            && !held.record().container.is_profile()
            && let Err(e) = held.remove()
        {
            tracing::warn!("removing an unused record: {e}");
        }
    }
}

/// The start token of a session's leader that waits behind its gate. macOS can answer
/// `ESRCH` for a child in the moment after it started (seen on a builder): the gate
/// cannot exit before it is released, so the read is tried again for a short while.
fn leader_token(pid: u32) -> io::Result<u64> {
    let mut tries = 0;
    loop {
        match hgl_ai_cap::procs::Process::open(pid).and_then(|p| p.start_token()) {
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
/// becomes the command; on end of file (the owner gone) it runs nothing.
const GATE: &str =
    r#"IFS= read -r go || exit 125; [ "$go" = go ] || exit 125; exec "$@" </dev/null"#;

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

#[cfg(test)]
mod tests {
    use super::*;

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
    const MODULES: [(&str, &str); 13] = [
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
        ("cache.rs", include_str!("../cache.rs")),
        ("service.rs", include_str!("../service.rs")),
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
        "hgl_ai_cap::run(",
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
    /// query `hgl_ai_seatbelt::fetch_env::resolve_rust` makes is read-only too:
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
}
