//! Starting the vendor's CLI and reading its lines: v2's `crates/seats/src/proc.rs`,
//! its shared half (`run_with_env` as [`run`], `Masker`, `Ended`, `reap`, `read_lines`,
//! `read_tail`, `missing_program`).
//!
//! The CLI reads the prompt through a pipe and leads a process group of its own. Stdout
//! is read line by line under a hard per-line bound, and every line and the stderr tail
//! are masked. When it exits, [`run`] ends what is left of its group and of the
//! processes carrying its marker `HGL_AI_TURN`, and reports whether it could verify
//! that none is left.
//!
//! Not carried, by #2395's table: the cap (`CapCommand`, `Stopper`, the memory and time
//! limits) is roles' run of `hgl-ai cap`, which ends the whole run from outside; the turn
//! lock given to the child (`TurnLock`, `verified_turn_flock`, the lock holders' listing)
//! is **tree**'s; the Seatbelt wrapper is **cap**'s. With them go `Stop` and the
//! `Ended` variants that only they see (cmd.seat.run.v1 leaves them out).

use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read, Write as _};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::time::Instant;

use super::unattended;

/// The environment marker of a turn's processes.
pub const MARKER: &str = "HGL_AI_TURN";

/// Environment variable for the per-turn bridge note credential.
pub const NOTE_TOKEN_ENV: &str = "HGL_AI_NOTE_TOKEN";

/// Values under this many bytes are never secrets (v2 `MIN_SECRET_BYTES`, hgl-ai#1129).
pub const MIN_SECRET_BYTES: usize = 8;

/// A command to start.
#[derive(Clone, PartialEq, Eq)]
pub struct CmdSpec {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
    pub cwd: PathBuf,
    /// Prompt bytes delivered on a pipe, then EOF.
    pub input: Vec<u8>,
}

impl std::fmt::Debug for CmdSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CmdSpec")
            .field("program", &self.program)
            .field("args", &"[omitted]")
            .field("env", &"[omitted]")
            .field("cwd", &self.cwd)
            .field("input", &"[omitted]")
            .finish()
    }
}

/// Literal values to remove before output reaches any consumer.
#[derive(Clone, Default)]
pub struct Masker {
    secrets: Vec<Vec<u8>>,
}

impl Masker {
    pub fn add(&mut self, value: &[u8]) {
        // A value under the secret minimum (hgl-ai#1129) is never masked from any source:
        // it carries no real secret, and its literal would eat ordinary output — session
        // ids included (a `CLAUDE_CODE_ATTRIBUTION_HEADER=0` redacted every `0`).
        if value.len() < MIN_SECRET_BYTES {
            return;
        }
        if !self.secrets.iter().any(|s| s == value) {
            self.secrets.push(value.to_vec());
            self.secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
        }
    }

    fn output(&self, input: &mut Vec<u8>, eof: bool) -> Vec<u8> {
        let longest = self.secrets.first().map_or(1, Vec::len);
        let safe = if eof {
            input.len()
        } else {
            input.len().saturating_sub(longest - 1)
        };
        let mut out = Vec::new();
        let mut pos = 0;
        while pos < safe {
            if let Some(secret) = self.secrets.iter().find(|s| input[pos..].starts_with(s)) {
                out.extend_from_slice(b"[redacted]");
                pos += secret.len();
            } else {
                out.push(input[pos]);
                pos += 1;
            }
        }
        input.drain(..pos);
        out
    }

    pub fn line(&self, line: &str) -> String {
        String::from_utf8_lossy(&self.output(&mut line.as_bytes().to_vec(), true)).into_owned()
    }
}

fn secret_key(key: &std::ffi::OsStr) -> bool {
    matches!(
        key.to_str(),
        Some(
            "GH_TOKEN"
                | "GITHUB_TOKEN"
                | "CLAUDE_CODE_OAUTH_TOKEN"
                | "ANTHROPIC_API_KEY"
                | "ANTHROPIC_AUTH_TOKEN"
                | "OPENAI_API_KEY"
                | "GEMINI_API_KEY"
                // The per-turn note send bearer token (hgl-ai#475): a child that prints
                // it must not put a usable turn credential in the captured output.
                | NOTE_TOKEN_ENV
        )
    )
}

/// The masker of one launch: every secret the child can see.
pub fn launch_masker(spec: &CmdSpec) -> Masker {
    let mut masker = Masker::default();
    for (key, value) in std::env::vars_os() {
        if allows(&key) && secret_key(&key) {
            masker.add(value.to_string_lossy().as_bytes());
        }
    }
    for (key, value) in &spec.env {
        if secret_key(key) {
            masker.add(value.to_string_lossy().as_bytes());
        }
    }
    masker
}

/// How a run ended, as cmd.seat.run.v1 has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ended {
    /// The command exited by itself (128 + N when signal N ended it).
    Exited(i32),
    /// Not started this time; a retry may start it.
    SpawnFailed(String),
    /// Can never start as given: the program is missing or not executable, or the command
    /// line is over the system's limit (`E2BIG`). A retry fails alike.
    CannotStart(String),
}

impl Ended {
    pub fn success(&self) -> bool {
        *self == Ended::Exited(0)
    }
}

#[derive(Debug)]
pub struct Run {
    pub ended: Ended,
    /// The last bytes of stderr.
    pub stderr_tail: String,
    /// Stdout lines longer than the bound, skipped.
    pub long_lines: usize,
    /// False if a process survived or cleanup could not verify its exit.
    pub reaped: bool,
}

/// Limits of one run that the adaptor itself holds; time and memory are the cap's.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// TERM to KILL, for what is left of the group once the CLI exited.
    pub kill_grace: Duration,
    /// Longest stdout line kept; longer lines are skipped.
    pub max_line: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            kill_grace: Duration::from_secs(5),
            max_line: 16 << 20,
        }
    }
}

/// How to find the processes of one run.
#[derive(Debug, Clone, Default)]
pub struct TreeId {
    /// The value of [`MARKER`] in the run's environment.
    pub marker: Option<String>,
    /// The process group the CLI leads.
    pub pgid: Option<i32>,
}

const STDERR_TAIL: usize = 16 * 1024;
const DRAIN: Duration = Duration::from_secs(2);
const REAP_WAIT: Duration = Duration::from_secs(10);

/// Which inherited variables reach the CLI. A run is always under a login, which the
/// spec names: no inherited login of any runtime reaches it (v2's provider policy,
/// hgl-ai#2453). Everything else is passed on unchanged: the environment that roles
/// gives the run is the adaptor's own (cmd.seat.run.v1 `env`). v2 kept an allow-list
/// on macOS because its Seatbelt profile gave the rest; that sandbox is cap's now.
pub fn allows(key: &std::ffi::OsStr) -> bool {
    let key = key.to_str().unwrap_or("");
    !key.starts_with("ANTHROPIC_")
        && !matches!(
            key,
            "CLAUDE_CONFIG_DIR"
                | "CLAUDE_CODE_OAUTH_TOKEN"
                | "CODEX_HOME"
                | "OPENAI_API_KEY"
                | "CODEX_API_KEY"
        )
}

fn configure_child_env(
    cmd: &mut Command,
    spec: &CmdSpec,
    inherited: impl Iterator<Item = OsString>,
) {
    for key in inherited {
        if !allows(&key) {
            cmd.env_remove(key);
        }
    }
    cmd.envs(unattended::ENV.iter().copied());
    // Explicit settings override any removals of inherited values.
    cmd.envs(spec.env.iter().map(|(key, value)| (key, value)));
}

/// Run `spec`; see the module notes. `marker` tags the run's processes, and each line
/// of stdout, masked, goes to `on_line`.
pub async fn run(
    spec: &CmdSpec,
    masker: &Masker,
    limits: Limits,
    marker: &str,
    mut on_line: impl FnMut(&str) + Send,
) -> Run {
    if let Some(why) = missing_program(spec) {
        return not_started(Ended::CannotStart(why));
    }
    let mut cmd = match unattended::command(&spec.program) {
        Ok(cmd) => cmd,
        Err(_) => return not_started(Ended::SpawnFailed("cannot prepare CLI".into())),
    };
    configure_child_env(&mut cmd, spec, std::env::vars_os().map(|(key, _)| key));
    cmd.args(&spec.args).current_dir(&spec.cwd);
    cmd.env(MARKER, marker);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut tree = TreeId {
        marker: Some(marker.to_string()),
        pgid: None,
    };
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let msg = format!("{}: {e}", spec.program.display());
            // The program was found, so `ENOENT` with the directory present is its
            // interpreter missing.
            let never = e.raw_os_error() == Some(libc::E2BIG)
                || (e.kind() == std::io::ErrorKind::NotFound && spec.cwd.is_dir());
            return not_started(if never {
                Ended::CannotStart(msg)
            } else {
                Ended::SpawnFailed(msg)
            });
        }
    };
    // The CLI leads its own session, and so its process group.
    tree.pgid = i32::try_from(child.id()).ok();
    let mut guard = Guard { tree: tree.clone() };
    if let Some(mut w) = child.stdin.take() {
        let input = spec.input.clone();
        // Ends with the command at the latest (`EPIPE`), if it never reads its stdin.
        tokio::task::spawn_blocking(move || {
            let _ = w.write_all(&input);
        });
    }
    let stderr_masker = masker.clone();
    let stdout = child.stdout.take().expect("piped");
    let stderr = child.stderr.take().expect("piped");
    let (ltx, mut lrx) = mpsc::channel::<Line>(64);
    let max = limits.max_line;
    let _reader = tokio::task::spawn_blocking(move || read_lines(stdout, max, ltx));
    let err_task = tokio::task::spawn_blocking(move || read_tail(stderr, &stderr_masker));
    let mut waiter = tokio::task::spawn_blocking(move || child.wait());

    let mut out_open = true;
    let mut long_lines = 0;
    let mut on = |l: Line| match l {
        Line::Text(l) => on_line(&masker.line(&l)),
        Line::TooLong(n) => {
            long_lines += 1;
            tracing::warn!(
                bytes = n,
                max = limits.max_line,
                "skipped an over-long line of agent output"
            );
        }
    };
    let waited = loop {
        tokio::select! {
            l = lrx.recv(), if out_open => match l {
                Some(l) => on(l),
                None => out_open = false,
            },
            r = &mut waiter => break r,
        }
    };
    // The rest of stdout; a helper still holding the pipe cannot hold the run.
    let _ = tokio::time::timeout(DRAIN, async {
        while out_open {
            match lrx.recv().await {
                Some(l) => on(l),
                None => out_open = false,
            }
        }
    })
    .await;
    drop(lrx);
    let reaped = reap(&tree, limits.kill_grace, REAP_WAIT).await;
    if reaped {
        guard.disarm();
    }
    let stderr_tail = match tokio::time::timeout(DRAIN, err_task).await {
        Ok(Ok(s)) => s,
        _ => String::new(),
    };
    let ended = match waited {
        Ok(Ok(status)) => Ended::Exited(exit_status(status)),
        Ok(Err(e)) => Ended::SpawnFailed(format!("waiting: {e}")),
        Err(e) => Ended::SpawnFailed(format!("waiting: {e}")),
    };
    Run {
        ended,
        stderr_tail,
        long_lines,
        reaped,
    }
}

/// The status, 128 + N for signal N.
fn exit_status(status: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt as _;
    status
        .code()
        .or_else(|| status.signal().map(|s| 128 + s))
        .unwrap_or(1)
}

pub fn not_started(ended: Ended) -> Run {
    Run {
        ended,
        stderr_tail: String::new(),
        long_lines: 0,
        reaped: true,
    }
}

/// Why `spec.program` cannot run: no such executable (on `PATH` for a bare name; a path
/// is taken from the command's directory). `None` when it is there, or `PATH` is unset.
pub fn missing_program(spec: &CmdSpec) -> Option<String> {
    let p = &spec.program;
    let bare = p.parent().is_none_or(|d| d.as_os_str().is_empty());
    let found = if bare {
        let path = spec
            .env
            .iter()
            .rev()
            .find(|(k, _)| k == "PATH")
            .map(|(_, v)| v.clone())
            .or_else(|| std::env::var_os("PATH"))?;
        std::env::split_paths(&path).any(|d| executable(&d.join(p)))
    } else {
        executable(&spec.cwd.join(p))
    };
    (!found).then(|| {
        let on = if bare { " on PATH" } else { "" };
        format!("{}: no such executable{on}", p.display())
    })
}

pub fn executable(p: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// Ends the tree if [`run`] is dropped or unwinds before reaping it.
struct Guard {
    tree: TreeId,
}

impl Guard {
    fn disarm(&mut self) {
        self.tree = TreeId::default();
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        imp::signal(&self.tree, libc::SIGKILL);
    }
}

#[derive(Default)]
struct Listing {
    pids: Vec<i32>,
    // What could not be read can block completion but cannot authorize a signal.
    inconclusive: bool,
}

impl Listing {
    fn gone(&self) -> bool {
        self.pids.is_empty() && !self.inconclusive
    }
}

/// SIGTERM what is left of the tree, wait up to `grace`, SIGKILL, wait up to `wait`.
/// `true` when nothing of it is left.
pub async fn reap(t: &TreeId, grace: Duration, wait: Duration) -> bool {
    let initial = imp::listing(t);
    if initial.pids.is_empty() {
        return initial.gone();
    }
    imp::signal(t, libc::SIGTERM);
    if gone_within(t, grace).await {
        return true;
    }
    imp::signal(t, libc::SIGKILL);
    if gone_within(t, wait).await {
        return true;
    }
    tracing::error!(left = ?members(t), "could not verify run cleanup after SIGKILL");
    false
}

async fn gone_within(t: &TreeId, d: Duration) -> bool {
    let end = Instant::now() + d;
    loop {
        if imp::listing(t).gone() {
            return true;
        }
        if Instant::now() >= end {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Live (non-zombie) processes of the tree, never this process.
pub fn members(t: &TreeId) -> Vec<i32> {
    imp::listing(t).pids
}

/// Send `sig` to the run's process group, if it has one.
fn signal_group(t: &TreeId, sig: libc::c_int) {
    if let Some(g) = t.pgid.filter(|g| *g > 1) {
        // SAFETY: killpg(2) only sends a signal.
        unsafe {
            libc::killpg(g, sig);
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    //! The group and the marker's carriers, from `/proc`.
    use super::{Listing, MARKER, TreeId, signal_group};
    use std::collections::BTreeSet;
    use std::io::Read as _;

    pub(super) fn listing(t: &TreeId) -> Listing {
        if t.marker.is_none() && t.pgid.is_none() {
            return Listing::default();
        }
        let me = std::process::id() as i32;
        let my_exe = std::fs::read_link("/proc/self/exe").ok();
        let mut out = BTreeSet::new();
        let marker = t
            .marker
            .as_ref()
            .map(|m| format!("{MARKER}={m}").into_bytes());
        let mut result = Listing::default();
        if let Ok(rd) = std::fs::read_dir("/proc") {
            for e in rd.flatten() {
                let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<i32>().ok()) else {
                    continue;
                };
                if pid == me {
                    continue;
                }
                let Some((_, ppid, pgrp)) = stat(pid) else {
                    continue;
                };
                // A child of this process between fork and exec holds a copy of this
                // process's environment; it is not of the run.
                let forking = ppid == me
                    && my_exe.is_some()
                    && std::fs::read_link(format!("/proc/{pid}/exe")).ok() == my_exe;
                if forking {
                    continue;
                }
                if t.pgid.is_some_and(|g| g == pgrp)
                    || marker.as_ref().is_some_and(|m| has_env(pid, m))
                {
                    out.insert(pid);
                }
            }
        } else {
            result.inconclusive = true;
        }
        result.pids = out
            .into_iter()
            .filter(|p| {
                *p != me && *p > 1 && stat(*p).is_some_and(|(s, _, _)| s != 'Z' && s != 'X')
            })
            .collect();
        result
    }

    /// `(state, ppid, pgrp)`.
    fn stat(pid: i32) -> Option<(char, i32, i32)> {
        let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // `pid (comm) state ppid pgrp ...`; comm may hold spaces and parens.
        let rest = &s[s.rfind(')')? + 1..];
        let mut f = rest.split_whitespace();
        let state = f.next()?.chars().next()?;
        let ppid = f.next()?.parse().ok()?;
        let pgrp = f.next()?.parse().ok()?;
        Some((state, ppid, pgrp))
    }

    fn has_env(pid: i32, needle: &[u8]) -> bool {
        let Ok(f) = std::fs::File::open(format!("/proc/{pid}/environ")) else {
            return false;
        };
        let mut buf = Vec::new();
        if f.take(1 << 20).read_to_end(&mut buf).is_err() {
            return false;
        }
        buf.split(|b| *b == 0).any(|kv| kv == needle)
    }

    pub fn signal(t: &TreeId, sig: libc::c_int) {
        for pid in listing(t).pids {
            // SAFETY: kill(2) only sends a signal; no memory is shared.
            unsafe {
                libc::kill(pid, sig);
            }
        }
        signal_group(t, sig);
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    //! Without `/proc`: the run's process group, by signal 0. v2 listed it with libproc
    //! (`hgl_ai_cap::procs`), cap's crate, which a unit does not link; a group that
    //! answers signal 0 still has a member.
    use super::{Listing, TreeId, signal_group};

    pub(super) fn listing(t: &TreeId) -> Listing {
        let Some(g) = t.pgid.filter(|g| *g > 1) else {
            return Listing::default();
        };
        // SAFETY: signal zero checks existence only.
        let alive = unsafe { libc::killpg(g, 0) } == 0;
        Listing {
            pids: if alive { vec![g] } else { Vec::new() },
            inconclusive: false,
        }
    }

    pub fn signal(t: &TreeId, sig: libc::c_int) {
        signal_group(t, sig);
    }
}

/// Whether `pid` is a live process, not a zombie: what the tests check after a reap.
pub fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 checks existence only.
    if unsafe { libc::kill(pid, 0) } != 0 {
        return false;
    }
    if cfg!(target_os = "linux") {
        std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| {
            s.rfind(')')
                .and_then(|i| s[i + 1..].split_whitespace().next())
                .is_some_and(|st| st != "Z" && st != "X")
        })
    } else {
        true
    }
}

enum Line {
    Text(String),
    /// A line over the bound, skipped; its length.
    TooLong(usize),
}

/// Send stdout lines of at most `max` bytes; memory stays bounded whatever the agent
/// prints. Runs on a blocking thread until EOF or until the receiver is gone.
fn read_lines(r: impl Read, max: usize, tx: mpsc::Sender<Line>) {
    let mut r = BufReader::with_capacity(64 * 1024, r);
    let mut buf: Vec<u8> = Vec::new();
    let mut over: Option<usize> = None;
    loop {
        let avail = match r.fill_buf() {
            Ok(a) => a,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        if avail.is_empty() {
            break;
        }
        let nl = avail.iter().position(|b| *b == b'\n');
        let n = nl.unwrap_or(avail.len());
        match &mut over {
            Some(skipped) => *skipped += n,
            None if buf.len() + n > max => {
                over = Some(buf.len() + n);
                buf = Vec::new();
            }
            None => buf.extend_from_slice(&avail[..n]),
        }
        r.consume(if nl.is_some() { n + 1 } else { n });
        if nl.is_some() {
            let line = match over.take() {
                Some(skipped) => Line::TooLong(skipped),
                None => Line::Text(String::from_utf8_lossy(&std::mem::take(&mut buf)).into_owned()),
            };
            if tx.blocking_send(line).is_err() {
                return;
            }
        }
    }
    let last = match over {
        Some(skipped) => Some(Line::TooLong(skipped)),
        None if !buf.is_empty() => Some(Line::Text(String::from_utf8_lossy(&buf).into_owned())),
        None => None,
    };
    if let Some(l) = last {
        let _ = tx.blocking_send(l);
    }
}

/// The masked tail of stderr. v2 also wrote it to the bridge's turn log; the adaptor
/// keeps no log of its own.
fn read_tail(mut r: impl Read, masker: &Masker) -> String {
    let mut tail: Vec<u8> = Vec::new();
    let mut pending = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = match r.read(&mut buf) {
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => 0,
        };
        pending.extend_from_slice(&buf[..n]);
        let masked = masker.output(&mut pending, n == 0);
        tail.extend_from_slice(&masked);
        if tail.len() > 2 * STDERR_TAIL {
            tail.drain(..tail.len() - STDERR_TAIL);
        }
        if n == 0 {
            break;
        }
    }
    if tail.len() > STDERR_TAIL {
        tail.drain(..tail.len() - STDERR_TAIL);
    }
    String::from_utf8_lossy(&tail).into_owned()
}

/// v2's `crates/seats/src/proc/testing.rs`, the parts the moved tests use.
#[cfg(any(test, feature = "integration"))]
#[doc(hidden)]
pub mod testing {
    use super::{CmdSpec, Limits};

    /// A value of `HGL_AI_TURN` unique per process and per call: `reap` kills every
    /// process carrying a run's marker, so a fixed one lets two test runs on one host
    /// kill each other's children (hgl-ai#77, hgl-ai#72).
    pub fn marker(name: &str) -> String {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        format!("test-{name}-{}-{n}", std::process::id())
    }

    pub fn sh(script: &str, cwd: &std::path::Path) -> CmdSpec {
        CmdSpec {
            program: "sh".into(),
            args: vec!["-c".into(), script.into()],
            env: vec![],
            cwd: cwd.to_path_buf(),
            input: vec![],
        }
    }

    pub fn limits() -> Limits {
        Limits {
            kill_grace: std::time::Duration::from_millis(500),
            max_line: 1024,
        }
    }

    pub fn pids(p: &std::path::Path) -> Vec<i32> {
        std::fs::read_to_string(p)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.trim().parse().ok())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;

    /// v2's `provider_policy_removes_native_credentials`, on every platform: v2 kept an
    /// allow-list on macOS, whose Seatbelt profile was the bridge's (see [`allows`]).
    #[test]
    fn a_login_run_removes_inherited_credentials() {
        let spec = sh("", std::path::Path::new("."));
        let mut cmd = unattended::command(&spec.program).unwrap();
        let inherited = [
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_CONFIG_DIR",
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_BASE_URL",
            "GH_TOKEN",
            "HGL_AI_CONFIG",
            "XDG_RUNTIME_DIR",
            "DBUS_SESSION_BUS_ADDRESS",
            "CARGO_HOME",
        ];
        configure_child_env(&mut cmd, &spec, inherited.into_iter().map(OsString::from));
        let edits: std::collections::BTreeMap<_, _> = cmd.get_envs().collect();
        for key in &inherited[..4] {
            assert_eq!(edits.get(std::ffi::OsStr::new(key)).copied(), Some(None));
        }
        for key in &inherited[4..] {
            assert!(
                !edits.contains_key(std::ffi::OsStr::new(key)),
                "{key} must be inherited"
            );
        }
    }

    /// v2's `codex_login_turn_drops_inherited_keys_and_sets_its_home`, for Claude's
    /// variable: inherited keys and the native `CLAUDE_CONFIG_DIR` are removed and the
    /// login's directory is set.
    #[test]
    fn a_login_run_drops_inherited_keys_and_sets_its_directory() {
        let mut spec = sh("", std::path::Path::new("."));
        spec.env = vec![("CLAUDE_CONFIG_DIR".into(), "logins/claude-b".into())];
        let mut cmd = unattended::command(&spec.program).unwrap();
        cmd.env("ANTHROPIC_API_KEY", "bridge-anthropic-key")
            .env("CLAUDE_CODE_OAUTH_TOKEN", "bridge-oauth-token")
            .env("CLAUDE_CONFIG_DIR", "native/.claude");
        configure_child_env(
            &mut cmd,
            &spec,
            [
                "ANTHROPIC_API_KEY",
                "CLAUDE_CODE_OAUTH_TOKEN",
                "CLAUDE_CONFIG_DIR",
                "PATH",
            ]
            .into_iter()
            .map(OsString::from),
        );
        let edits: std::collections::BTreeMap<_, _> = cmd.get_envs().collect();
        let edit = |key: &str| edits.get(std::ffi::OsStr::new(key)).copied();
        assert_eq!(edit("ANTHROPIC_API_KEY"), Some(None));
        assert_eq!(edit("CLAUDE_CODE_OAUTH_TOKEN"), Some(None));
        assert_eq!(
            edit("CLAUDE_CONFIG_DIR"),
            Some(Some("logins/claude-b".as_ref()))
        );
        assert_eq!(edit("PATH"), None);
    }

    /// v2's `macos_seat_keeps_task_environment_after_filtering_inherited_values`: the
    /// task's environment reaches the CLI after the filter.
    #[test]
    fn the_task_environment_is_kept_after_filtering() {
        let mut spec = sh("", std::path::Path::new("."));
        spec.env = vec![
            ("CARGO_TARGET_DIR".into(), "task/build".into()),
            ("HGL_AI_TASK_DIR".into(), "task".into()),
        ];
        let mut cmd = unattended::command(&spec.program).unwrap();
        configure_child_env(
            &mut cmd,
            &spec,
            ["CARGO_TARGET_DIR", "HGL_AI_TASK_DIR", "HGL_AI_SEAT"]
                .into_iter()
                .map(OsString::from),
        );
        let edits: std::collections::BTreeMap<_, _> = cmd.get_envs().collect();
        let edit = |key: &str| edits.get(std::ffi::OsStr::new(key)).copied();
        assert_eq!(edit("CARGO_TARGET_DIR"), Some(Some("task/build".as_ref())));
        assert_eq!(edit("HGL_AI_TASK_DIR"), Some(Some("task".as_ref())));
        // Passed on unchanged: no edit.
        assert_eq!(edit("HGL_AI_SEAT"), None);
    }

    /// v2's `stderr_masks_split_reads_before_log_and_tail`, the tail half (no log).
    #[test]
    fn stderr_masks_split_reads_before_the_tail() {
        struct Chunks(&'static [u8]);
        impl std::io::Read for Chunks {
            fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
                let n = self.0.len().min(out.len()).min(3);
                out[..n].copy_from_slice(&self.0[..n]);
                self.0 = &self.0[n..];
                Ok(n)
            }
        }
        let mut masker = Masker::default();
        masker.add(b"secret-token");
        let tail = read_tail(Chunks(b"before secret-token after"), &masker);
        assert_eq!(tail, "before [redacted] after");
    }

    #[test]
    fn literal_masker_handles_split_and_overlapping_secrets() {
        let mut m = Masker::default();
        m.add(b"secret-token");
        m.add(b"secret-t");
        let mut pending = Vec::new();
        let mut output = Vec::new();
        for chunk in [b"before sec".as_slice(), b"ret-", b"token and secret-t!"] {
            pending.extend_from_slice(chunk);
            output.extend(m.output(&mut pending, false));
        }
        output.extend(m.output(&mut pending, true));
        assert_eq!(output, b"before [redacted] and [redacted]!");
        assert_eq!(
            m.line(r#"{"token":"secret-token"}"#),
            r#"{"token":"[redacted]"}"#
        );
    }

    /// hgl-ai#1129: values under the secret minimum are never masked from any source —
    /// masking a flag like `CLAUDE_CODE_ATTRIBUTION_HEADER=0` would redact every `0` of
    /// a session id. Real-length secrets still mask.
    #[test]
    fn short_values_are_never_masked() {
        let mut m = Masker::default();
        m.add(b"0");
        m.add(b"short7c");
        m.add(b"exactly8");
        let line = r#"{"type":"result","session_id":"16ce0b0c-0d4f-4a1e-8f0a-9d3e5f7a1bc0"}"#;
        assert_eq!(m.line(line), line);
        assert_eq!(m.line("x exactly8 y"), "x [redacted] y");
        m.add(b"fake-token-123456789");
        assert_eq!(m.line("x fake-token-123456789 y"), "x [redacted] y");
    }

    #[test]
    fn the_turn_note_token_is_a_masked_credential() {
        assert!(secret_key(std::ffi::OsStr::new(NOTE_TOKEN_ENV)));
    }
}
