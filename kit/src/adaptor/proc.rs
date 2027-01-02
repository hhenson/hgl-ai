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

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use super::unattended;

/// The environment marker of a turn's processes.
pub const MARKER: &str = "HGL_AI_TURN";

/// The turn's landed-programs directory, which stays last on `PATH`.
pub const TURN_PROGRAMS_DIR_ENV: &str = "HGL_AI_TURN_PROGRAMS_DIR";

pub use crate::hub::relay::NOTE_TOKEN_ENV;

/// Supply Cargo before the runtime starts so tool shells can inherit it without
/// relying on a login profile. Keep the service's tool search order, skip when
/// `<cargo>/bin` is already on `PATH`, and insert immediately before `keep_last`
/// when `PATH` ends with `keep_last`.
// new-copy: exception: moved to kit for hgl-ai#8771; adaptor copies removed in hgl-ai#8773, hgl-ai#8774, hgl-ai#8776
pub fn cargo_path(
    path: Option<OsString>,
    cargo_home: Option<&OsStr>,
    home: Option<OsString>,
    keep_last: Option<&Path>,
) -> Option<OsString> {
    let cargo_home = cargo_home.map(PathBuf::from).filter(|p| p.is_absolute());
    // With no PATH the tools search the system's directories: keep them
    // beside a configured Cargo.
    let path = path.or_else(|| cargo_home.as_ref().map(|_| "/usr/bin:/bin".into()))?;
    let cargo = cargo_home.or_else(|| {
        // v2's `AccountPaths::cargo_home`: `$HOME`'s `.cargo`.
        home.filter(|p| !p.is_empty())
            .map(|p| Path::new(&p).join(".cargo"))
    })?;
    if !cargo.is_absolute() {
        return None;
    }
    let bin = cargo.join("bin");
    let keep_last = keep_last.filter(|dir| !dir.as_os_str().is_empty());
    let mut parts: Vec<_> = std::env::split_paths(&path).collect();
    if !parts.contains(&bin) {
        if keep_last.is_some_and(|dir| parts.last().is_some_and(|last| last == dir)) {
            parts.insert(parts.len() - 1, bin);
        } else {
            parts.push(bin);
        }
    }
    std::env::join_paths(parts).ok()
}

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
        // ids included (a flag set to `0` redacted every `0`).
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

/// Mask the secret keys named by the adaptor and always the per-turn note token
/// (hgl-ai#475), even when the adaptor supplies no keys.
pub fn launch_masker(spec: &CmdSpec, secret_keys: &[&str]) -> Masker {
    let mut masker = Masker::default();
    for (key, value) in &spec.env {
        if key == NOTE_TOKEN_ENV || key.to_str().is_some_and(|k| secret_keys.contains(&k)) {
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
pub struct LoginEnv<'a> {
    /// Inherited variables that would override the login.
    pub exclude: &'a [&'a str],
    /// Whole families of variables to exclude.
    pub exclude_prefixes: &'a [&'a str],
}

impl LoginEnv<'_> {
    pub fn allows(&self, key: &std::ffi::OsStr) -> bool {
        let key = key.to_str().unwrap_or("");
        !self
            .exclude_prefixes
            .iter()
            .any(|prefix| key.starts_with(prefix))
            && !self.exclude.contains(&key)
    }

    /// Filter the kit's environment before adding the adaptor's own settings.
    pub fn inherited(&self, ctx: &crate::command::Ctx) -> Vec<(OsString, OsString)> {
        ctx.env
            .iter()
            .filter(|(key, _)| self.allows(key))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect()
    }
}

/// Run `spec`; see the module notes. `marker` tags the run's processes, and each line
/// of stdout, masked, goes to `on_line`. Use `overrides` only for public unattended
/// settings. Credentials belong in `spec.env` so [`launch_masker`] sees them.
pub async fn run(
    spec: &CmdSpec,
    overrides: &[(&str, &str)],
    masker: &Masker,
    limits: Limits,
    marker: &str,
    mut on_line: impl FnMut(&str),
) -> Run {
    if let Some(why) = missing_program(spec) {
        return not_started(Ended::CannotStart(why));
    }
    let mut cmd = match unattended::command(&spec.program, &spec.env, overrides) {
        Ok(cmd) => cmd,
        Err(_) => return not_started(Ended::SpawnFailed("cannot prepare CLI".into())),
    };
    cmd.args(&spec.args).current_dir(&spec.cwd);
    cmd.env(MARKER, marker);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut tree = TreeId {
        marker: Some(marker.to_string()),
        pgid: None,
    };
    let before = imp::pids();
    // Tokio registers all three pipes for cancellable I/O. A detached helper
    // may keep any of them open after the CLI exits.
    let mut child = match tokio::process::Command::from(cmd).spawn() {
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
    tree.pgid = child.id().and_then(|id| i32::try_from(id).ok());
    // Read before it is waited for, so its pid is still its own.
    let since = tree.pgid.and_then(started);
    let since = since.map(|tick| Since { tick, before });
    let mut guard = Guard { tree: tree.clone() };
    let mut stdin = child.stdin.take().expect("piped");
    let stdout = child.stdout.take().expect("piped");
    let stderr = child.stderr.take().expect("piped");
    let mut io = tokio::task::JoinSet::new();
    let input = spec.input.clone();
    io.spawn(async move {
        let _ = stdin.write_all(&input).await;
    });
    let stderr_masker = masker.clone();
    let (ltx, mut lrx) = mpsc::channel::<Line>(64);
    let max = limits.max_line;
    io.spawn(read_lines(stdout, max, ltx));
    let (send_tail, tail) = oneshot::channel();
    io.spawn(async move {
        let _ = send_tail.send(read_tail(stderr, &stderr_masker).await);
    });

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
            r = child.wait() => break r,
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
    let reaped = reap_since(&tree, since.as_ref(), limits.kill_grace, REAP_WAIT).await;
    if reaped {
        guard.disarm();
    }
    let stderr_tail = match tokio::time::timeout(DRAIN, tail).await {
        Ok(Ok(s)) => s,
        _ => String::new(),
    };
    io.shutdown().await;
    let ended = match waited {
        Ok(status) => Ended::Exited(exit_status(status)),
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
            .map(|(_, v)| v)?;
        std::env::split_paths(path).any(|d| executable(&d.join(p)))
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
    /// The processes that make it so.
    unread: Vec<i32>,
}

impl Listing {
    fn gone(&self) -> bool {
        self.pids.is_empty() && !self.inconclusive
    }
}

/// SIGTERM what is left of the tree, wait up to `grace`, SIGKILL, wait up to `wait`.
/// `true` when nothing of it is left.
pub async fn reap(t: &TreeId, grace: Duration, wait: Duration) -> bool {
    reap_since(t, None, grace, wait).await
}

/// The start of a run's CLI, which a process of the run is no older than.
#[derive(Debug, Clone)]
pub struct Since {
    /// When it started ([`started`]).
    pub tick: u64,
    /// The processes that were there before it. A tick is long enough for one of them and
    /// the CLI to start in the same.
    pub before: BTreeSet<i32>,
}

/// [`reap`], of a run whose CLI started at `since`: a process of this user and control
/// group that is no older, and whose environment cannot be read, may be of the run. It is
/// never signalled. It has the `grace` to go, as one that is just ending does; then the
/// answer is `false`.
pub async fn reap_since(
    t: &TreeId,
    since: Option<&Since>,
    grace: Duration,
    wait: Duration,
) -> bool {
    let initial = imp::listing(t, since);
    if initial.gone() {
        return true;
    }
    if !initial.pids.is_empty() {
        imp::signal(t, libc::SIGTERM);
    }
    let mut left = listed_within(t, since, grace, Listing::gone).await;
    if !left.pids.is_empty() {
        imp::signal(t, libc::SIGKILL);
        left = listed_within(t, since, wait, |l| l.pids.is_empty()).await;
    }
    if !left.gone() {
        tracing::error!(left = ?left.pids, unread = ?left.unread, "could not verify run cleanup");
    }
    left.gone()
}

/// The processes of the tree once `done` holds of them, or after `d`.
async fn listed_within(
    t: &TreeId,
    since: Option<&Since>,
    d: Duration,
    done: fn(&Listing) -> bool,
) -> Listing {
    let end = Instant::now() + d;
    loop {
        let listing = imp::listing(t, since);
        if done(&listing) || Instant::now() >= end {
            return listing;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Live (non-zombie) processes of the tree, never this process.
pub fn members(t: &TreeId) -> Vec<i32> {
    imp::listing(t, None).pids
}

/// When `pid` started, in the kernel's ticks since the boot; `None` where it is gone, or
/// where the system has no `/proc`.
pub fn started(pid: i32) -> Option<u64> {
    imp::started(pid)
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

/// The fields of `/proc/PID/stat` from the third, `state`, on. The line is `pid (comm)
/// state ppid pgrp ...`; the name may hold spaces, parentheses and bytes that are no UTF-8
/// (the kernel cuts it at a length, in the middle of a character), so it is read as bytes
/// up to the last `)`, and the numeric fields as ASCII.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn stat_fields(line: &[u8]) -> Option<impl Iterator<Item = &[u8]>> {
    let end = line.iter().rposition(|b| *b == b')')? + 1;
    Some(
        line[end..]
            .split(|b| b.is_ascii_whitespace())
            .filter(|f| !f.is_empty()),
    )
}

fn number<T: std::str::FromStr>(field: &[u8]) -> Option<T> {
    std::str::from_utf8(field).ok()?.parse().ok()
}

/// The 22nd field of a `stat` line, `starttime`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn stat_started(line: &[u8]) -> Option<u64> {
    number(stat_fields(line)?.nth(19)?)
}

/// `(state, ppid, pgrp)` of a `stat` line.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn stat_state(line: &[u8]) -> Option<(char, i32, i32)> {
    let mut f = stat_fields(line)?;
    let state = char::from(*f.next()?.first()?);
    Some((state, number(f.next()?)?, number(f.next()?)?))
}

/// The real uid on the `Uid:` line of `/proc/PID/status`, read from bytes as the name above
/// it need not be UTF-8.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn status_uid(status: &[u8]) -> Option<u32> {
    let line = status
        .split(|b| *b == b'\n')
        .find_map(|l| l.strip_prefix(b"Uid:"))?;
    number(
        line.split(|b| b.is_ascii_whitespace())
            .find(|f| !f.is_empty())?,
    )
}

#[cfg(target_os = "linux")]
mod imp {
    //! The group and the marker's carriers, from `/proc`.
    use super::{Listing, MARKER, Since, TreeId, signal_group};
    use std::collections::BTreeSet;
    use std::io::Read as _;

    /// Every process there is.
    pub(super) fn pids() -> BTreeSet<i32> {
        let rd = std::fs::read_dir("/proc").into_iter().flatten().flatten();
        rd.filter_map(|e| e.file_name().to_str()?.parse().ok())
            .collect()
    }

    pub(super) fn listing(t: &TreeId, since: Option<&Since>) -> Listing {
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
                if t.pgid.is_some_and(|g| g == pgrp) {
                    out.insert(pid);
                } else if let Some(m) = &marker {
                    match has_env(pid, m) {
                        Ok(true) => _ = out.insert(pid),
                        Ok(false) => {}
                        Err(_) if may_be_since(since, pid) => result.unread.push(pid),
                        Err(_) => {}
                    }
                }
            }
        } else {
            result.inconclusive = true;
        }
        result.inconclusive |= !result.unread.is_empty();
        result.pids = out
            .into_iter()
            .filter(|p| {
                *p != me && *p > 1 && stat(*p).is_some_and(|(s, _, _)| s != 'Z' && s != 'X')
            })
            .collect();
        result
    }

    fn group_of(pid: &str) -> Option<String> {
        std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()
    }

    /// The bytes of `/proc/PID/stat`: the task name in it need not be UTF-8, as where the
    /// kernel cut it in the middle of a character.
    fn raw_stat(pid: i32) -> Option<Vec<u8>> {
        std::fs::read(format!("/proc/{pid}/stat")).ok()
    }

    /// The 22nd field, `starttime`.
    pub(super) fn started(pid: i32) -> Option<u64> {
        super::stat_started(&raw_stat(pid)?)
    }

    /// `(state, ppid, pgrp)`.
    fn stat(pid: i32) -> Option<(char, i32, i32)> {
        super::stat_state(&raw_stat(pid)?)
    }

    /// Whether `pid` is a zombie or gone.
    pub(super) fn ended(pid: i32) -> bool {
        stat(pid).is_none_or(|(s, _, _)| s == 'Z' || s == 'X')
    }

    /// Whether `needle` is in the environment of `pid`; the error where the kernel does
    /// not let this process read it. One that has gone has none.
    fn has_env(pid: i32, needle: &[u8]) -> std::io::Result<bool> {
        let mut buf = Vec::new();
        let read = std::fs::File::open(format!("/proc/{pid}/environ"))
            .and_then(|f| f.take(1 << 20).read_to_end(&mut buf));
        match read {
            Ok(_) => Ok(buf.split(|b| *b == 0).any(|kv| kv == needle)),
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => Err(e),
            Err(_) => Ok(false),
        }
    }

    /// A live process of this user and of this process's control group that started no
    /// earlier than the run, such as an agent that keeps its memory from other processes.
    /// One of another user or group, as of another service or another capped run, is not
    /// of this run.
    fn may_be_since(since: Option<&Since>, pid: i32) -> bool {
        // SAFETY: getuid(2) only returns a number.
        let me = unsafe { libc::getuid() };
        let status = std::fs::read(format!("/proc/{pid}/status")).unwrap_or_default();
        let uid = super::status_uid(&status);
        let no_older = |run: &Since| {
            started(pid)
                .is_some_and(|p| p > run.tick || (p == run.tick && !run.before.contains(&pid)))
        };
        since.is_some_and(no_older)
            && uid == Some(me)
            && group_of(&pid.to_string()) == group_of("self")
            // The environment of one that has ended cannot be read either.
            && stat(pid).is_some_and(|(s, _, _)| s != 'Z' && s != 'X')
    }

    pub fn signal(t: &TreeId, sig: libc::c_int) {
        for pid in listing(t, None).pids {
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
    use super::{Listing, Since, TreeId, signal_group};
    use std::collections::BTreeSet;

    pub(super) fn pids() -> BTreeSet<i32> {
        BTreeSet::new()
    }

    pub(super) fn listing(t: &TreeId, _: Option<&Since>) -> Listing {
        let Some(g) = t.pgid.filter(|g| *g > 1) else {
            return Listing::default();
        };
        // SAFETY: signal zero checks existence only.
        let alive = unsafe { libc::killpg(g, 0) } == 0;
        Listing {
            pids: if alive { vec![g] } else { Vec::new() },
            ..Listing::default()
        }
    }

    pub(super) fn started(_: i32) -> Option<u64> {
        None
    }

    /// What libproc says of a process.
    #[derive(Debug, PartialEq)]
    pub(super) enum Lookup {
        /// Its state: a zombie, or not.
        Found { zombie: bool },
        /// No such process.
        Gone,
        /// The lookup is refused, as under the single-user Seatbelt profile
        /// (`process-info-pidinfo`, hgl-ai#407): it says nothing of the process.
        Denied,
    }

    pub(super) fn lookup(pid: i32) -> Lookup {
        let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
        let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
        // The argument 1 makes the call answer for a zombie too.
        // SAFETY: `info` has room for `size` bytes, and any bytes are a valid value of it.
        let (n, info) = unsafe {
            let to = info.as_mut_ptr().cast();
            let n = libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 1, to, size);
            (n, info.assume_init())
        };
        if n == size {
            return Lookup::Found {
                zombie: info.pbi_status == libc::SZOMB,
            };
        }
        match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::ESRCH) => Lookup::Gone,
            _ => Lookup::Denied,
        }
    }

    /// Whether `pid`, a child of this process, has ended and is not collected yet: `waitid`
    /// with `WNOWAIT` leaves it to be collected by whoever waits for it. `None` for one
    /// that is not a child, of which it says nothing.
    pub(super) fn uncollected_child(pid: i32) -> Option<bool> {
        // SAFETY: a zeroed siginfo_t is valid and waitid only writes it.
        let (waited, info) = unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
            let waited = libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, flags);
            (waited, info)
        };
        (waited == 0).then_some(info.si_pid == pid)
    }

    /// Whether `pid`, which answers signal 0, is a zombie. A refused lookup is not an end:
    /// of a child of this process `waitid` tells a zombie, of any other `getpgid` does, and
    /// what no call can tell is taken to run.
    pub(super) fn ended(pid: i32) -> bool {
        match lookup(pid) {
            Lookup::Found { zombie } => zombie,
            Lookup::Gone => true,
            Lookup::Denied => ended_unseen(pid),
        }
    }

    /// [`ended`] where the lookup is refused.
    pub(super) fn ended_unseen(pid: i32) -> bool {
        uncollected_child(pid).unwrap_or_else(|| has_no_group(pid))
    }

    /// Whether the kernel finds no process `pid` to tell the group of. On macOS `getpgid`
    /// passes over a zombie, as `killpg` does and signal 0 to a PID does not. So a helper
    /// that a run ended, and that launchd has not collected yet, has ended here as it has
    /// for [`listing`] (hgl-ai#6130). Any other error says nothing of the process.
    fn has_no_group(pid: i32) -> bool {
        // SAFETY: getpgid(2) only returns a number.
        let group = unsafe { libc::getpgid(pid) };
        group == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    }

    pub fn signal(t: &TreeId, sig: libc::c_int) {
        signal_group(t, sig);
    }
}

/// Whether `pid` is a live process, not a zombie: what the tests check after a reap.
pub fn alive(pid: i32) -> bool {
    alive_with(pid, imp::ended)
}

fn alive_with(pid: i32, ended: fn(i32) -> bool) -> bool {
    // Zero and negative arguments to kill select groups of processes.
    if pid <= 0 {
        return false;
    }
    // SAFETY: signal 0 checks existence only.
    let answers = unsafe { libc::kill(pid, 0) } == 0;
    // A zombie answers too, until its parent collects it.
    answers && !ended(pid)
}

enum Line {
    Text(String),
    /// A line over the bound, skipped; its length.
    TooLong(usize),
}

/// Send stdout lines of at most `max` bytes; memory stays bounded whatever the agent
/// prints. Ends at EOF, on cancellation or when the receiver is gone.
async fn read_lines(r: impl AsyncRead + Unpin, max: usize, tx: mpsc::Sender<Line>) {
    let mut r = BufReader::with_capacity(64 * 1024, r);
    let mut buf: Vec<u8> = Vec::new();
    let mut over: Option<usize> = None;
    loop {
        let avail = match r.fill_buf().await {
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
            if tx.send(line).await.is_err() {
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
        let _ = tx.send(l).await;
    }
}

/// The masked tail of stderr. v2 also wrote it to the bridge's turn log; the adaptor
/// keeps no log of its own.
async fn read_tail(mut r: impl AsyncRead + Unpin, masker: &Masker) -> String {
    let mut tail: Vec<u8> = Vec::new();
    let mut pending = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = match r.read(&mut buf).await {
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
pub mod testing {
    use super::{CmdSpec, Limits};

    /// What the libproc lookup says of `pid` on macOS: `running`, `zombie`, `gone` or
    /// `denied`.
    #[cfg(target_os = "macos")]
    pub fn lookup(pid: i32) -> &'static str {
        use super::imp::Lookup;
        match super::imp::lookup(pid) {
            Lookup::Found { zombie: false } => "running",
            Lookup::Found { zombie: true } => "zombie",
            Lookup::Gone => "gone",
            Lookup::Denied => "denied",
        }
    }

    /// [`super::alive`] as it is where the lookup is refused (the single-user Seatbelt
    /// profile): signal 0, for a child of this process `waitid`, and for any other
    /// `getpgid`.
    #[cfg(target_os = "macos")]
    pub fn alive_when_lookup_is_denied(pid: i32) -> bool {
        super::alive_with(pid, super::imp::ended_unseen)
    }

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
            env: vec![("PATH".into(), "/usr/bin:/bin".into())],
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
    use super::*;

    #[test]
    fn a_process_group_is_never_a_live_pid() {
        for pid in [0, -1, -42, i32::MIN] {
            assert!(!alive(pid));
            #[cfg(target_os = "macos")]
            assert!(!testing::alive_when_lookup_is_denied(pid));
        }
    }

    const LOGIN: LoginEnv<'static> = LoginEnv {
        exclude: &["LOGIN_DIR", "LOGIN_TOKEN"],
        exclude_prefixes: &["PROVIDER_"],
    };

    fn context(keys: &[&str]) -> crate::command::Ctx {
        crate::command::Ctx {
            env: keys
                .iter()
                .map(|k| ((*k).into(), "caller".into()))
                .collect(),
            ..Default::default()
        }
    }

    /// v2's `provider_policy_removes_native_credentials`.
    #[test]
    fn a_login_run_removes_inherited_credentials() {
        let keys = [
            "LOGIN_TOKEN",
            "LOGIN_DIR",
            "PROVIDER_API_KEY",
            "PROVIDER_BASE_URL",
            "OTHER_TOKEN",
            "HGL_AI_CONFIG",
            "XDG_RUNTIME_DIR",
            "DBUS_SESSION_BUS_ADDRESS",
            "CARGO_HOME",
        ];
        let env = LOGIN.inherited(&context(&keys));
        let cmd = unattended::command("agent", &env, &[]).unwrap();
        let edits: std::collections::BTreeMap<_, _> = cmd.get_envs().collect();
        for key in &keys[..4] {
            assert!(!edits.contains_key(std::ffi::OsStr::new(key)));
        }
        for key in &keys[4..] {
            assert_eq!(edits[std::ffi::OsStr::new(key)], Some("caller".as_ref()));
        }
    }

    const REST: &[u8] = b" S 1 77 78 0 -1 4194560 1 2 3 4 5 6 7 8 20 0 1 0 9999 123 456\n";

    /// hgl-ai#3195: a name cut in the middle of its last character, or one with spaces and
    /// parentheses, hides neither the numeric fields nor the state.
    #[test]
    fn a_task_name_that_is_no_utf8_or_has_parentheses_hides_no_field() {
        let names: [&[u8]; 4] = [
            b"plain",
            // "\u{20ac}" is E2 82 AC; the last byte is cut off.
            b"helper-\xe2\x82",
            b"a) S 2 3 (b c",
            b"\xff\xfe) (\xe2",
        ];
        for name in names {
            let mut line = b"4242 (".to_vec();
            line.extend_from_slice(name);
            line.extend_from_slice(b")");
            line.extend_from_slice(REST);
            assert_eq!(stat_state(&line), Some(('S', 1, 77)), "{name:?}");
            assert_eq!(stat_started(&line), Some(9999), "{name:?}");
        }
        assert_eq!(stat_state(b"4242 (x"), None);
        assert_eq!(stat_state(b"4242 (x) S 1"), None);
        assert_eq!(stat_started(b"4242 (x) S 1 2"), None);
    }

    #[test]
    fn the_uid_is_read_from_bytes_whatever_the_name_holds() {
        let mut status =
            b"Name:\thelper-\xe2\x82\nUmask:\t0022\nUid:\t1000\t1000\t1000\t1000\n".to_vec();
        assert_eq!(status_uid(&status), Some(1000));
        status.extend_from_slice(b"Gid:\t5\t5\t5\t5\n");
        assert_eq!(status_uid(&status), Some(1000));
        assert_eq!(status_uid(b"Name:\t\xff\n"), None);
        assert_eq!(status_uid(b"Uid:\tx\n"), None);
    }

    /// The login directory overrides any inherited directory.
    #[test]
    fn a_login_run_drops_inherited_keys_and_sets_its_directory() {
        let mut env = LOGIN.inherited(&context(&["PROVIDER_API_KEY", "LOGIN_TOKEN", "LOGIN_DIR"]));
        env.push(("LOGIN_DIR".into(), "logins/login-b".into()));
        let cmd = unattended::command("agent", &env, &[]).unwrap();
        let edits: std::collections::BTreeMap<_, _> = cmd.get_envs().collect();
        let edit = |key: &str| edits.get(std::ffi::OsStr::new(key)).copied();
        assert_eq!(edit("PROVIDER_API_KEY"), None);
        assert_eq!(edit("LOGIN_TOKEN"), None);
        assert_eq!(edit("LOGIN_DIR"), Some(Some("logins/login-b".as_ref())));
    }

    #[test]
    fn the_task_environment_is_kept_after_filtering() {
        let mut env = LOGIN.inherited(&context(&[
            "HGL_AI_TASK_DIR",
            "HGL_AI_SEAT",
            "CARGO_TARGET_DIR",
        ]));
        env.push(("HGL_AI_TASK_DIR".into(), "task".into()));
        let cmd = unattended::command("agent", &env, &[]).unwrap();
        let edits: std::collections::BTreeMap<_, _> = cmd.get_envs().collect();
        let edit = |key: &str| edits.get(std::ffi::OsStr::new(key)).copied();
        assert_eq!(edit("CARGO_TARGET_DIR"), Some(Some("caller".as_ref())));
        assert_eq!(edit("HGL_AI_TASK_DIR"), Some(Some("task".as_ref())));
        assert_eq!(edit("HGL_AI_SEAT"), Some(Some("caller".as_ref())));
    }

    /// v2's `stderr_masks_split_reads_before_log_and_tail`, the tail half (no log).
    #[tokio::test]
    async fn stderr_masks_split_reads_before_the_tail() {
        let (mut writer, reader) = tokio::io::duplex(3);
        let write = async move {
            writer
                .write_all(b"before secret-token after")
                .await
                .unwrap();
        };
        let mut masker = Masker::default();
        masker.add(b"secret-token");
        let ((), tail) = tokio::join!(write, read_tail(reader, &masker));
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
    /// masking a flag like `FLAG=0` would redact every `0` of
    /// a session id. Real-length secrets still mask.
    #[test]
    fn short_values_are_never_masked() {
        let mut m = Masker::default();
        m.add(b"0");
        m.add(b"short7c");
        m.add(b"exactly8");
        let line = r#"{"id":"16ce0b0c-0d4f-4a1e-8f0a-9d3e5f7a1bc0"}"#;
        assert_eq!(m.line(line), line);
        assert_eq!(m.line("x exactly8 y"), "x [redacted] y");
        m.add(b"fake-token-123456789");
        assert_eq!(m.line("x fake-token-123456789 y"), "x [redacted] y");
    }

    #[test]
    fn the_turn_note_token_is_a_masked_credential() {
        let mut ctx = context(&[]);
        ctx.env
            .insert(NOTE_TOKEN_ENV.into(), "example-token".into());
        let mut spec = testing::sh("", std::path::Path::new("."));
        spec.env = LOGIN.inherited(&ctx);
        assert_eq!(
            launch_masker(&spec, &[]).line("a example-token b"),
            "a [redacted] b"
        );
        spec.env.push(("OTHER_TOKEN".into(), "other-secret".into()));
        assert_eq!(
            launch_masker(&spec, &["OTHER_TOKEN"]).line("example-token other-secret"),
            "[redacted] [redacted]"
        );
    }

    // new-copy: exception: moved to kit for hgl-ai#8771; adaptor copies removed in hgl-ai#8773, hgl-ai#8774, hgl-ai#8776
    #[test]
    fn cargo_path_keeps_service_tools_and_keeps_last_directory_last() {
        let split = |p: &OsStr| std::env::split_paths(p).collect::<Vec<_>>();
        let path = cargo_path(
            Some("/usr/bin:/bin".into()),
            None,
            Some("/user".into()),
            None,
        )
        .unwrap();
        assert_eq!(
            split(&path),
            [
                PathBuf::from("/usr/bin"),
                PathBuf::from("/bin"),
                PathBuf::from("/user/.cargo/bin"),
            ]
        );
        let path = cargo_path(
            Some(path),
            Some(OsStr::new("/opt/rust")),
            Some("/user".into()),
            None,
        )
        .unwrap();
        assert_eq!(
            split(&path),
            [
                PathBuf::from("/usr/bin"),
                PathBuf::from("/bin"),
                PathBuf::from("/user/.cargo/bin"),
                PathBuf::from("/opt/rust/bin"),
            ]
        );
        for unusable in ["", "rust"] {
            let path = cargo_path(
                Some("/bin".into()),
                Some(OsStr::new(unusable)),
                Some("/user".into()),
                None,
            );
            assert_eq!(path.unwrap(), "/bin:/user/.cargo/bin");
        }
        assert!(cargo_path(Some("/bin".into()), None, Some("relative".into()), None).is_none());
        let dedup = cargo_path(
            Some("/user/.cargo/bin:/bin".into()),
            None,
            Some("/user".into()),
            None,
        )
        .unwrap();
        assert_eq!(split(&dedup).len(), 2);
        assert!(cargo_path(None, None, Some("/user".into()), None).is_none());
        let fallback = cargo_path(
            None,
            Some(OsStr::new("/opt/rust")),
            Some("/user".into()),
            None,
        );
        assert_eq!(fallback.unwrap(), "/usr/bin:/bin:/opt/rust/bin");

        // Inserts immediately before keep_last when PATH ends with keep_last.
        let keep = Path::new("/turn/programs");
        let before_last = cargo_path(
            Some("/usr/bin:/bin:/turn/programs".into()),
            None,
            Some("/scratch/account".into()),
            Some(keep),
        )
        .unwrap();
        assert_eq!(
            split(&before_last),
            [
                PathBuf::from("/usr/bin"),
                PathBuf::from("/bin"),
                PathBuf::from("/scratch/account/.cargo/bin"),
                PathBuf::from("/turn/programs"),
            ]
        );
        // Single-entry PATH ending with keep_last still keeps keep_last last.
        let only_last = cargo_path(
            Some("/turn/programs".into()),
            Some(OsStr::new("/opt/rust")),
            None,
            Some(keep),
        )
        .unwrap();
        assert_eq!(
            split(&only_last),
            [
                PathBuf::from("/opt/rust/bin"),
                PathBuf::from("/turn/programs"),
            ]
        );
        // Already present on PATH: leaves order unchanged and adds no duplicate.
        let already = cargo_path(
            Some(before_last.clone()),
            None,
            Some("/scratch/account".into()),
            Some(keep),
        )
        .unwrap();
        assert_eq!(already, before_last);
        // keep_last not at the end (or empty): appends at the end.
        let mid = cargo_path(
            Some("/turn/programs:/usr/bin".into()),
            None,
            Some("/scratch/account".into()),
            Some(keep),
        )
        .unwrap();
        assert_eq!(
            split(&mid),
            [
                PathBuf::from("/turn/programs"),
                PathBuf::from("/usr/bin"),
                PathBuf::from("/scratch/account/.cargo/bin"),
            ]
        );
        let empty_keep = cargo_path(
            Some("/usr/bin:".into()),
            None,
            Some("/scratch/account".into()),
            Some(Path::new("")),
        )
        .unwrap();
        assert_eq!(
            split(&empty_keep),
            [
                PathBuf::from("/usr/bin"),
                PathBuf::from(""),
                PathBuf::from("/scratch/account/.cargo/bin"),
            ]
        );
    }
}
