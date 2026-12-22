use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::cap::{CapSpec, Method};
use crate::container::{self, NONCE_ENV};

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
                let out =
                    Command::new(std::env::var_os("HGL_AI_CAP").unwrap_or_else(|| "cap".into()))
                        .args([
                            "1G",
                            "--time",
                            "10s",
                            "--profile",
                            "build",
                            "--",
                            "/usr/bin/true",
                        ])
                        .stdin(Stdio::null())
                        .output();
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

/// How long a recorded command's leftovers have between TERM and KILL.
const GRACE: Duration = Duration::from_secs(5);

/// The most bytes of a piped child's output kept in its log.
const PIPED_LOG_BYTES: u64 = 64 << 20;

/// A captured command's memory: Git's, with no time limit (as before it was recorded).
const CAPTURE_MEM: u64 = 8 << 30;
const CAPTURE_TIME: Duration = Duration::from_secs(1800);

/// Starts a lane's children; see the module documentation.
#[derive(Clone, Default)]
pub struct Launcher {
    recorder: Option<Arc<Recorder>>,
    waits: crate::waits::Live,
}

struct Recorder {
    records: Records,
    method: Method,
    /// Whether another process's environment can be read, so that the nonce finds every
    /// process of a command: not on macOS.
    sees_nonce: bool,
    /// Former holders' records whose command is not proven gone. Their locks stay held.
    kept: std::sync::Mutex<Vec<Dead>>,
}

/// One command about to start, recorded or not.
pub struct Launch {
    recorded: Option<(Held, Method)>,
    roots: Vec<PathBuf>,
    readable: Vec<PathBuf>,
    profile: &'static str,
    // Where Git's configuration is read from, if not the command's directory.
    config_dir: Option<PathBuf>,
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
                sees_nonce: cfg!(not(target_os = "macos")),
                kept: Default::default(),
            })),
            waits: Default::default(),
        }
    }

    pub(crate) fn with_waits(mut self, waits: crate::waits::Live) -> Launcher {
        self.waits = waits;
        self
    }

    /// A launcher that cannot find a command by its nonce, as on macOS.
    #[cfg(test)]
    pub(crate) fn without_nonces(dir: PathBuf) -> Launcher {
        let mut launcher = Self::recorded(dir, Method::Rlimit);
        let recorder = launcher.recorder.as_mut().and_then(Arc::get_mut);
        recorder.expect("a new launcher").sees_nonce = false;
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
            })?;
            Some((held, r.method))
        } else {
            None
        };
        Ok(Launch {
            recorded,
            roots: roots.iter().map(|p| p.to_path_buf()).collect(),
            readable: readable.iter().map(|p| p.to_path_buf()).collect(),
            config_dir: None,
            diagnostics: None,
            registration: None,
            profile: match what {
                "fetch" | "toolchain" => "fetch",
                "source" => "source",
                _ => "build",
            },
        })
    }
    /// Take over the commands of former holders, before anything is cleaned: kill what
    /// each record's container holds, then remove the records proven empty (a slice), and
    /// those that prove nothing (a session) after the kill. A record whose command may
    /// still run is kept: [`Launcher::settle`] answers for its roots. Records live
    /// processes hold are left alone.
    pub fn take_over(&self) -> io::Result<Survey> {
        let Some(r) = &self.recorder else {
            return Ok(Survey::default());
        };
        let waits = self.waits.get();
        let mut s = Survey::default();
        let mut found = std::mem::take(&mut *r.kept());
        found.extend(r.records.dead()?);
        // Each cap gets its TERM first, so that they end their commands side by side.
        let stopping: Vec<bool> = found.iter().map(Dead::stop_cap).collect();
        for (dead, stopping) in found.into_iter().zip(stopping) {
            s.dead += 1;
            let Some(record) = dead.record.clone() else {
                s.unproven.push(None);
                s.killed += container::kill_carriers(dead.nonce());
                r.settled(dead, true)?;
                continue;
            };
            match &record.container {
                Container::Slice { .. } | Container::Scope { .. } => {
                    s.killed += container::kill_carriers(&record.nonce);
                    s.unproven.push(Some(record.roots.clone()));
                    r.settled(dead, true)?;
                }
                #[cfg(target_os = "macos")]
                Container::Profile { sid, leader, .. } => {
                    let tree = dead.profile_tree()?;
                    s.killed += tree.recover(Some((*sid, *leader)))?;
                    s.proven += 1;
                    dead.remove()?;
                }
                Container::Session { sid, leader } => {
                    // Without a session id the command never got its permit.
                    let mut ended = sid.is_none() || rebooted(*leader);
                    if let Some(sid) = sid {
                        let session = container::Session {
                            sid: *sid,
                            leader: *leader,
                            nonce: &record.nonce,
                        };
                        // cap runs its command in another session, so only cap or the
                        // nonce can end it. A cap that exits by itself ended it.
                        ended |= stopping && container::leader_exits(&session, waits.cap_grace);
                        s.killed += usize::from(stopping);
                        s.killed += container::empty_session(&session, GRACE);
                    }
                    if r.sees_nonce {
                        s.killed += container::kill_carriers(&record.nonce);
                    }
                    s.unproven.push(Some(record.roots.clone()));
                    r.settled(dead, ended)?;
                }
            }
        }
        // The kept ones are locked by this process.
        s.live = r.records.live()?.saturating_sub(r.kept().len());
        Ok(s)
    }

    /// Whether no former holder's command may still write in `dir` (anywhere, for
    /// `None`). One that the nonce finds is killed again; the error names the record.
    pub fn settle(&self, dir: Option<&str>) -> io::Result<()> {
        let Some(r) = &self.recorder else {
            return Ok(());
        };
        let mut unproven = None;
        // Not in the loop's head, where the lock would be held through the loop.
        let kept = std::mem::take(&mut *r.kept());
        for dead in kept {
            if r.sees_nonce {
                container::kill_carriers(dead.nonce());
            }
            let name = dead.path();
            let touches = dead.record.as_ref().is_none_or(|record| {
                record.roots.iter().any(|root| {
                    dir.is_none_or(|dir| {
                        Path::new(root).starts_with(dir) || Path::new(dir).starts_with(root)
                    })
                })
            });
            if !r.settled(dead, false)? && touches {
                unproven.get_or_insert(name);
            }
        }
        match unproven {
            None => Ok(()),
            Some(name) => Err(io::Error::other(format!(
                "the command of a former builder may still run (record {})",
                name.display()
            ))),
        }
    }
}

impl Recorder {
    fn kept(&self) -> std::sync::MutexGuard<'_, Vec<Dead>> {
        self.kept.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Remove the record of a command that is gone, or keep it. Where the nonce finds the
    /// command's processes it decides, else `ended`. Whether the command is gone.
    fn settled(&self, dead: Dead, ended: bool) -> io::Result<bool> {
        let gone = if self.sees_nonce {
            container::nonce_carriers(dead.nonce()).is_empty()
        } else {
            ended
        };
        if gone {
            dead.remove()?;
        } else {
            tracing::warn!(record = %dead.path().display(), "a former builder's command may still run");
            self.kept().push(dead);
        }
        Ok(gone)
    }
}

/// Whether the host started again after the process with start token `leader` began: the
/// tokens only rise until then, and this process is later.
fn rebooted(leader: Option<u64>) -> bool {
    let own = crate::procs::Process::open(std::process::id()).and_then(|p| p.start_token());
    leader.is_some_and(|leader| own.is_ok_and(|own| own < leader))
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
        self.capped(cmd, spec, file.into(), Box::new(err), cancel, r)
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
        // The command, and with it this process's copies of the write end, is consumed
        // by the spawn.
        let r = self.capped(cmd, spec, writer.into(), Box::new(err), cancel, r);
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
        command
            .arg(format!("{}B", spec.mem_bytes))
            .args(["--profile", self.profile]);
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
        for root in &self.roots {
            command.arg("--writable").arg(root);
        }
        for root in &self.readable {
            command.arg("--readable").arg(root);
        }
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
        gated
            .stdin(Stdio::piped())
            .stdout(stdout)
            .stderr(Stdio::piped());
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
            r.launched = Some(started);
            // Drain cap concurrently and sweep the session before reaping its leader.
            let reader = child.stderr.take().unwrap();
            let output = std::thread::spawn(move || cap_output(reader, stderr));
            let exited = wait_for_exit(&child);
            *pid.lock().unwrap() = None;
            self.finish(exited.is_ok().then_some(&child));
            let status = reap(&child);
            let line = output
                .join()
                .map_err(|_| io::Error::other("cap reader failed"))?;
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
    pub(super) fn fetch_git(
        mut self,
        cmd: &Command,
        remaining: Duration,
        cancel: &Cancel,
    ) -> StepRun {
        self.profile = "fetch";
        let (_config, cmd) = match self.configure_git(cmd, true) {
            Ok(configured) => configured,
            Err(e) => {
                return StepRun {
                    error: Some(e.to_string()),
                    ..StepRun::default()
                };
            }
        };
        let spec = CapSpec::new(CAPTURE_MEM)
            .with_address_limit(false)
            .with_time(remaining.min(Duration::from_secs(30 * 60)));
        self.capped(
            &cmd,
            spec,
            Stdio::null(),
            Box::new(io::sink()),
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
            self.profile = "fetch";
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

    fn finish(&mut self, child: Option<&std::process::Child>) {
        let Some((held, _)) = self.recorded.take() else {
            return;
        };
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
        CapReply::Error(message) if matches!(status, 1 | 2 | 126 | 127) => {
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

    /// A record that a dead builder left for a session that `leader` led.
    fn left(dir: &Path, nonce: &str, sid: u32, leader: Option<u64>) -> PathBuf {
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
            roots: vec![dir.join("place/build").display().to_string()],
        };
        drop(records.create(record).unwrap());
        dir.join(format!("records/{nonce}.json"))
    }

    /// hgl-ai#3007: without the nonce only cap's own exit proves that its step is gone.
    #[test]
    fn a_step_that_cannot_be_found_keeps_its_record_and_its_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let place = |name: &str| dir.path().join(name).display().to_string();
        // cap died with the builder: no process has this id and token.
        let nonce = new_nonce().unwrap();
        let record = left(dir.path(), &nonce, std::process::id(), Some(1));
        let launcher = Launcher::without_nonces(dir.path().join("records"));
        let survey = launcher.take_over().unwrap();
        assert_eq!((survey.dead, survey.live, survey.killed), (1, 0, 0));
        assert!(record.is_file());
        let why = launcher.settle(Some(&place("place"))).unwrap_err();
        assert!(why.to_string().contains(record.to_str().unwrap()), "{why}");
        assert!(launcher.settle(None).is_err());
        launcher.settle(Some(&place("other"))).unwrap();
        // The next start finds it again.
        drop(launcher);
        let launcher = Launcher::without_nonces(dir.path().join("records"));
        launcher.take_over().unwrap();
        assert!(launcher.settle(Some(&place("place"))).is_err());
        drop(launcher);
        // A leader later than this process is from before a restart of the host.
        std::fs::remove_file(&record).unwrap();
        left(dir.path(), &nonce, std::process::id(), Some(u64::MAX));
        let launcher = Launcher::without_nonces(dir.path().join("records"));
        launcher.take_over().unwrap();
        launcher.settle(None).unwrap();
        assert!(!record.exists());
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
        std::fs::copy("/bin/cat", &helper).unwrap();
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
        let readings = (live_rss(&nonce, launched), live_rss(&nonce, Duration::MAX));
        drop(std::fs::OpenOptions::new().write(true).open(&end).unwrap());
        out.read_to_end(&mut Vec::new()).unwrap();
        drop(step.stdin.take());
        step.wait().unwrap();
        // Root may read it, and then it counts.
        assert_eq!(readings.0.is_none(), hidden);
        assert!(readings.1.is_some_and(|bytes| bytes > 0));
    }

    /// hgl-ai#3007: cap starts its step in another session, and the step ignores TERM.
    #[cfg(all(feature = "integration", target_os = "linux"))]
    #[test]
    fn a_takeover_ends_a_step_that_outlives_its_cap() {
        use std::os::unix::process::CommandExt as _;
        for cap_lives in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            // Of this run alone: the kill looks at every process of the host.
            let nonce = new_nonce().unwrap();
            let fifo = |name: &str| {
                let path = dir.path().join(name);
                assert!(
                    Command::new("mkfifo")
                        .arg(&path)
                        .status()
                        .unwrap()
                        .success()
                );
                path.display().to_string()
            };
            let (started, never) = (fifo("started"), fifo("never"));
            let step = format!("trap '' TERM; echo > {started}; read -r _ < {never}");
            let mut cap = Command::new("/bin/sh");
            // It exits on TERM and leaves the step, as a killed cap does.
            cap.args(["-c", r#"trap 'exit 143' TERM; setsid sh -c "$1" & wait"#])
                .args(["cap", &step])
                .env(NONCE_ENV, &nonce);
            // SAFETY: setsid is async-signal-safe and has no arguments.
            unsafe {
                cap.pre_exec(|| {
                    libc::setsid();
                    Ok(())
                });
            }
            let mut cap = cap.spawn().unwrap();
            let leader = leader_token(cap.id()).unwrap();
            std::fs::read(&started).unwrap();
            if !cap_lives {
                cap.kill().unwrap();
                cap.wait().unwrap();
            }
            let record = left(dir.path(), &nonce, cap.id(), Some(leader));
            assert!(!container::nonce_carriers(&nonce).is_empty());
            // hgl-ai#3008: the real read finds the step.
            let resident = crate::driver::admission::live_rss(&nonce, Duration::MAX);
            assert_eq!(
                resident.is_some_and(|bytes| bytes > 0),
                cfg!(target_os = "linux")
            );
            let launcher = Launcher::recorded(dir.path().join("records"), Method::Rlimit);
            let survey = launcher.take_over().unwrap();
            let left = container::nonce_carriers(&nonce).len();
            container::kill_carriers(&nonce);
            assert_eq!(
                (left, record.exists()),
                (0, false),
                "cap lives: {cap_lives}, {survey:?}"
            );
            launcher.settle(None).unwrap();
            let _ = cap.wait();
        }
    }
}
