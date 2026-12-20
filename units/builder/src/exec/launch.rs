use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::cap::{CapSpec, Method};
use crate::container::{self, NONCE_ENV};

use super::record::{Container, Held, Record, Records};
use super::{Cancel, StepRun};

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
    roots: Vec<PathBuf>,
    profile: &'static str,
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
            profile: match what {
                "fetch" => "fetch",
                "source" => "source",
                _ => "build",
            },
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
                    s.killed += container::kill_carriers(&record.nonce);
                    s.unproven.push(Some(record.roots.clone()));
                    dead.remove()?;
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
        // The and with it this process's copies of the write end, is consumed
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
        if !spec.address_limit {
            command.arg("--no-address-limit");
        }
        for root in &self.roots {
            command.arg("--writable").arg(root);
        }
        command.arg("--");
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
        let before = children_cpu();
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
                child.stdin.take().unwrap().write_all(b"go\n")
            })();
            if let Err(e) = permit {
                *pid.lock().unwrap() = None;
                drop(child.stdin.take());
                let _ = child.wait();
                return Err(e);
            }
            r.launched = Some(started);
            // A descendant can inherit stderr and outlive cap. Drain concurrently
            // and sweep the session before waiting for EOF or reaping its leader.
            let reader = child.stderr.take().unwrap();
            let output = std::thread::spawn(move || cap_output(reader, stderr));
            let exited = wait_for_exit(&child);
            *pid.lock().unwrap() = None;
            self.finish(exited.is_ok().then_some(&child));
            let status = child.wait();
            let line = output
                .join()
                .map_err(|_| io::Error::other("cap reader failed"))?;
            exited?;
            let status = status?
                .code()
                .ok_or_else(|| io::Error::other("cap interrupted"))?;
            let outcome = line?;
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
        })();
        r.wall = started.elapsed();
        r.cpu = Some(children_cpu().saturating_sub(before));
        if cancel.is_cancelled() {
            r.stopped = true;
        } else if let Err(e) = result {
            r.error = Some(e.to_string());
            r.unreachable = true;
        }
        r
    }
    pub(super) fn fetch_git(self, cmd: &Command, remaining: Duration, cancel: &Cancel) -> StepRun {
        let spec = CapSpec::new(CAPTURE_MEM)
            .with_address_limit(false)
            .with_time(remaining.min(Duration::from_secs(30 * 60)));
        self.capped(
            cmd,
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
        let (reader, writer) = io::pipe()?;
        let output = std::thread::spawn(move || small_output(reader, limit));
        let run = self.capped(
            cmd,
            CapSpec::new(CAPTURE_MEM).with_address_limit(false),
            writer.into(),
            Box::new(io::sink()),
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
    pub fn capture(self, cmd: &Command) -> io::Result<Output> {
        busy_retry(|| self.tag(cmd).stdin(Stdio::null()).output())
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
    status: i32,
    command_status: i32,
    memory_limit: bool,
    time_limit: bool,
    stopped: bool,
    peak_bytes: Option<u64>,
}
fn cap_output(mut reader: impl io::Read, mut dest: Box<dyn io::Write>) -> io::Result<Outcome> {
    use std::io::Write;
    let mut bytes = [0; 8192];
    let mut line = Vec::new();
    let mut result = None;
    let mut invalid = false;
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
    result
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
