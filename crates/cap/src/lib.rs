//! Memory and time caps for a command tree (docs/design.md §1, docs/roles.md ROLE-17).
//!
//! Two methods, chosen by [`Method::detect`]:
//!
//! - [`Method::Scope`] (Linux with a reachable user systemd): the command runs
//!   in a transient scope, `systemd-run --user --scope -p MemoryMax=SIZE
//!   -p MemorySwapMax=0 -p OOMPolicy=stop`, so the whole tree shares one
//!   limit. At the limit the kernel kills the largest process and systemd
//!   stops the rest; the kill count and peak come from the scope's cgroup. A
//!   SIGKILL death at the peak counts as the limit too, for a kill the
//!   counters do not show yet.
//! - [`Method::Rlimit`] (macOS, a sandbox, a bare ssh command): every process
//!   gets an address-space limit of SIZE (`setrlimit(RLIMIT_AS)`, unless
//!   [`CapSpec::address_limit`] is off, as sanitizer builds need), and a
//!   watchdog kills the tree when its sampled resident total passes SIZE.
//!
//! Nesting (Linux scopes): a bridge turn runs in a transient slice of its own
//! ([`CapCommand::slice`], `app-hgl_ai_turn_<id>.slice`, `MemoryMax=SIZE`), and the
//! command's environment names it in [`SLICE_ENV`]. A cap started inside the turn
//! (`hgl-ai cap` run by the agent) puts its scope in that slice, so its own limit and
//! the turn's both hold and the turn's reaper sees its processes. A scope's report file
//! goes to the command's `TMPDIR` (the task's `tmp/`), never to the bridge's.
//!
//! [`CapCommand::process_group`] starts the command as the leader of a process group of
//! its own; signals to the tree also go to the group, which reaches processes that left
//! the parent chain where nothing else finds them (macOS).
//!
//! A time limit works like `timeout -k GRACE N`: TERM to the whole tree, then
//! KILL after the grace. A run that reached a limit ends with status 137 or
//! 143, never with a status that passes for a finished run, and
//! [`CapOutcome::report`] says what happened.
//!
//! Before a run, the soft `RLIMIT_NOFILE` is raised to the hard limit (clamped to
//! the kernel's ceiling on macOS) so the tree inherits it: parallel steps exhaust a
//! 1024 login or service default long before the host's allowance ([`nofile`]).
//!
//! [`run`] is the blocking entry point of `hgl-ai cap`. Other crates wrap a
//! [`std::process::Command`] in a [`CapCommand`], [`spawn`](CapCommand::spawn)
//! it, and call the blocking [`CapChild::wait`] (from async code, inside
//! `spawn_blocking`); [`Stopper::stop`] ends a run early from any thread.

#[macro_use]
extern crate hgl_ai_output;

#[cfg(target_os = "linux")]
pub mod admission;
pub mod container;
pub mod nofile;
pub mod procs;
pub mod remote_helper;

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// Prefix of every line this crate prints or reports.
pub const PREFIX: &str = "hgl-ai cap";
/// Exit status of a tree stopped with TERM (128 + 15).
pub const STATUS_TERM: i32 = 143;
/// Exit status of a tree stopped with KILL (128 + 9).
pub const STATUS_KILL: i32 = 137;

const POLL: Duration = Duration::from_millis(50);
#[cfg(target_os = "linux")]
const SAMPLE: Duration = Duration::from_millis(250);
#[cfg(not(target_os = "linux"))]
const SAMPLE: Duration = Duration::from_millis(500);
/// How long the scope's inner shell may outlive the KILL of its command, to write its report.
const SHELL_GRACE: Duration = Duration::from_secs(2);
/// How long the last processes of an ended cap may take to exit before its slice is left
/// to them.
const LINGER: Duration = Duration::from_millis(500);
const REPORT_ENV: &str = "HGL_AI_CAP_REPORT";
/// Names the turn slice a nested cap puts its scope in ([`CapCommand::slice`]).
pub const SLICE_ENV: &str = "HGL_AI_SLICE";
/// Names the share of the host an admitted cap runs under, for the caps inside it
/// ([`run_admitted`]).
pub const SHARE_ENV: &str = "HGL_AI_CAP_SHARE";
/// Ends [`SHARE_ENV`] where the cap has a slice that holds its whole tree.
const SLICED: &str = "/slice";
/// Longest wait for one `systemctl` call about a slice.
const SYSTEMCTL_WAIT: Duration = Duration::from_secs(10);
/// Bound on any small file read here (`/proc` entries, the scope report).
const SMALL_READ: u64 = 64 << 10;
/// Bound on a process listing (`cgroup.procs`).
const LIST_READ: u64 = 16 << 20;

/// Read at most `limit` bytes of a file as text; a longer file is cut off, never buffered whole.
fn read_limited(path: impl AsRef<Path>, limit: u64) -> io::Result<String> {
    use std::io::Read;
    let mut buf = Vec::new();
    std::fs::File::open(path)?
        .take(limit)
        .read_to_end(&mut buf)?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum CapError {
    #[error("invalid size {0:?}: use a number and a unit, such as 512M or 16G")]
    Size(String),
}

/// A memory and time cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapSpec {
    /// Memory limit of the whole tree, in bytes.
    pub mem_bytes: u64,
    /// Time limit from the start; `None` for no limit.
    pub time: Option<Duration>,
    /// Grace between TERM and KILL when the time limit is reached or the run is stopped.
    pub kill_after: Duration,
    /// [`Method::Rlimit`]: also give each process an address-space limit of `mem_bytes`.
    /// Off for sanitizer builds (ASan, TSan reserve terabytes of address space); the
    /// resident-memory watchdog still limits the tree.
    pub address_limit: bool,
}

impl CapSpec {
    pub const DEFAULT_KILL_AFTER: Duration = Duration::from_secs(10);

    /// A memory cap with no time limit and the default grace.
    pub fn new(mem_bytes: u64) -> CapSpec {
        CapSpec {
            mem_bytes,
            time: None,
            kill_after: CapSpec::DEFAULT_KILL_AFTER,
            address_limit: true,
        }
    }

    pub fn with_address_limit(self, address_limit: bool) -> CapSpec {
        CapSpec {
            address_limit,
            ..self
        }
    }

    pub fn with_time(self, time: Duration) -> CapSpec {
        CapSpec {
            time: Some(time),
            ..self
        }
    }

    pub fn with_kill_after(self, kill_after: Duration) -> CapSpec {
        CapSpec { kill_after, ..self }
    }
}

/// Parse a size such as `16G`, `512M`, `1.5G`, `64GiB` (powers of 1024). A unit is required.
pub fn parse_size(s: &str) -> Result<u64, CapError> {
    let err = || CapError::Size(s.to_string());
    let t = s.trim();
    let split = t
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(t.len());
    let (num, unit) = t.split_at(split);
    let upper = unit.to_ascii_uppercase();
    let shift = match upper.as_str() {
        "B" => 0,
        "K" | "KB" | "KIB" => 10,
        "M" | "MB" | "MIB" => 20,
        "G" | "GB" | "GIB" => 30,
        "T" | "TB" | "TIB" => 40,
        "P" | "PB" | "PIB" => 50,
        _ => return Err(err()),
    };
    let (int, frac) = num.split_once('.').unwrap_or((num, ""));
    if int.is_empty() && frac.is_empty() {
        return Err(err());
    }
    let whole: u64 = if int.is_empty() {
        0
    } else {
        int.parse().map_err(|_| err())?
    };
    let mut bytes = whole
        .checked_shl(shift)
        .filter(|b| b >> shift == whole)
        .ok_or_else(err)?;
    if !frac.is_empty() {
        let digits: u32 = frac.len().try_into().map_err(|_| err())?;
        let f: u128 = frac.parse().map_err(|_| err())?;
        let scale = 10u128.checked_pow(digits).ok_or_else(err)?;
        let part = (f << shift) / scale;
        bytes = bytes
            .checked_add(u64::try_from(part).map_err(|_| err())?)
            .ok_or_else(err)?;
    }
    if bytes == 0 { Err(err()) } else { Ok(bytes) }
}

pub use hgl_ai_output::format_size;

/// Format a duration as `90s`, `4m`, `2h`, or `1.5s`.
pub fn format_duration(d: Duration) -> String {
    let s = d.as_secs();
    if d.subsec_nanos() != 0 {
        format!("{:.1}s", d.as_secs_f64())
    } else if s != 0 && s.is_multiple_of(3600) {
        format!("{}h", s / 3600)
    } else if s != 0 && s.is_multiple_of(60) {
        format!("{}m", s / 60)
    } else {
        format!("{s}s")
    }
}

/// How the memory cap is enforced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    /// A systemd user scope: one cgroup limit for the whole tree (Linux).
    Scope,
    /// A per-process address-space limit and a sampled watchdog over the tree.
    Rlimit,
}

impl Method {
    /// [`Method::Scope`] when `systemd-run --user --scope` works here, else
    /// [`Method::Rlimit`]. Probed once per process.
    pub fn detect() -> Method {
        if scope_probe().is_some() {
            Method::Scope
        } else {
            Method::Rlimit
        }
    }

    /// The one-line warning to print before a run with this method, if any.
    pub fn warning(self, spec: &CapSpec) -> Option<String> {
        match self {
            Method::Scope => None,
            Method::Rlimit => Some(format!(
                "{PREFIX}: {}; using {}a sampled watchdog over the command tree instead",
                if cfg!(target_os = "linux") {
                    "the user's systemd is not reachable here"
                } else {
                    "no cgroup memory limit on this system"
                },
                if spec.address_limit {
                    format!(
                        "a per-process address-space limit of {} and ",
                        format_size(spec.mem_bytes)
                    )
                } else {
                    String::new()
                }
            )),
        }
    }
}

fn runtime_dir() -> PathBuf {
    match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(d) if !d.is_empty() => PathBuf::from(d),
        // SAFETY: getuid has no preconditions.
        _ => PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() })),
    }
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

/// How to start a scope here: `None` when it cannot be done, else the extra
/// `systemd-run` arguments. Since systemd 254, `systemd-run --scope` expands
/// `$VAR`, `${VAR}` and `$$` in the command's arguments unless told not to;
/// older versions neither expand nor know the option. Probed once per process.
fn scope_probe() -> Option<&'static [&'static str]> {
    static PROBED: OnceLock<Option<&'static [&'static str]>> = OnceLock::new();
    *PROBED.get_or_init(|| {
        if !cfg!(target_os = "linux") || find_on_path("systemd-run").is_none() {
            return None;
        }
        use std::os::unix::fs::FileTypeExt;
        if !std::fs::metadata(runtime_dir().join("bus")).is_ok_and(|m| m.file_type().is_socket()) {
            return None;
        }
        const NO_EXPAND: &[&str] = &["--expand-environment=no"];
        [NO_EXPAND, &[]].into_iter().find(|extra| scope_runs(extra))
    })
}

fn scope_runs(extra: &[&str]) -> bool {
    let probe = Command::new("systemd-run")
        .args(["--user", "--scope", "--quiet", "--collect"])
        .args(extra)
        .args(["--", "true"])
        .env("XDG_RUNTIME_DIR", runtime_dir())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = probe else { return false };
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(POLL),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

/// The transient slice of one bridge turn: `app-hgl_ai_turn_<id>.slice`, under `app.slice`
/// where systemd puts user scopes. `id` is reduced to `[a-z0-9_]` (a dash in a slice name
/// is a level of the hierarchy).
pub fn turn_slice(id: &str) -> String {
    let id: String = id
        .chars()
        .map(|c| c.to_ascii_lowercase())
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() {
                c
            } else {
                '_'
            }
        })
        .take(100)
        .collect();
    format!("app-hgl_ai_turn_{id}.slice")
}

/// Remove the turn slices of bridges that are gone: those `turn_slice` named after a
/// process id (its last but one part) that no longer runs, left by a bridge that died
/// before it could stop them. Returns the slices removed.
pub fn remove_stale_turn_slices() -> Vec<String> {
    let dir = runtime_dir().join("systemd").join("user.control");
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(slice) = name.strip_suffix(".d") else {
            continue;
        };
        let Some(id) = slice
            .strip_prefix("app-hgl_ai_turn_")
            .and_then(|r| r.strip_suffix(".slice"))
        else {
            continue;
        };
        let mut parts = id.rsplit('_');
        let (Some(_n), Some(pid)) = (parts.next(), parts.next()) else {
            continue;
        };
        let Ok(pid) = pid.parse::<libc::pid_t>() else {
            continue;
        };
        // SAFETY: signal 0 checks existence only.
        let gone = unsafe { libc::kill(pid, 0) } != 0
            && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        if gone && valid_slice(slice) {
            remove_slice(slice);
            out.push(slice.to_string());
        }
    }
    out
}

/// A slice unit name as [`SLICE_ENV`] may give it.
fn valid_slice(name: &str) -> bool {
    name.len() <= 255
        && name.len() > ".slice".len()
        && name.ends_with(".slice")
        && !name.starts_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':'))
}

/// Run a quiet command, waiting at most `wait`; whether it exited 0.
fn run_quiet(cmd: &mut Command, wait: Duration) -> bool {
    let child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = child else { return false };
    let deadline = Instant::now() + wait;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(POLL),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

fn systemctl(args: &[&str]) -> bool {
    run_quiet(
        Command::new("systemctl")
            .arg("--user")
            .args(args)
            .env("XDG_RUNTIME_DIR", runtime_dir()),
        SYSTEMCTL_WAIT,
    )
}

/// Give the slice `name` the turn's limits (a runtime drop-in; the slice is loaded on
/// first use): its memory, and `cpus` cores' time if set. Whether it worked.
fn make_slice(name: &str, spec: &CapSpec, cpus: Option<u32>) -> bool {
    let memory = format!("MemoryMax={}", spec.mem_bytes);
    let quota = cpus.map(|n| format!("CPUQuota={}%", u64::from(n) * 100));
    let mut args = vec![
        "set-property",
        "--runtime",
        name,
        &memory,
        "MemorySwapMax=0",
    ];
    args.extend(quota.as_deref());
    systemctl(&args)
}

/// Stop the slice and remove its drop-in. `--no-block`: a process still in it is the
/// caller's to reap ([`drain`]); systemd's own stop would wait for it.
fn remove_slice(name: &str) {
    systemctl(&["stop", "--no-block", name]);
    systemctl(&["revert", name]);
}

/// The last level of the slice an admitted cap's tree runs in; `id` is the share's.
fn cap_level(id: &str) -> String {
    format!("hgl_ai_cap_{id}")
}

/// Make the slice of an admitted cap, inside the slice this process's caps join. Unlike
/// [`make_slice`] it is a transient unit: no drop-in is left if this process is killed.
fn make_cap_slice(id: &str, spec: &CapSpec) -> Option<String> {
    let parent = container::parent_slice();
    let name = format!("{}-{}.slice", parent.strip_suffix(".slice")?, cap_level(id));
    let made = valid_slice(&name)
        && run_quiet(
            Command::new("busctl")
                .args(["--user", "call", "org.freedesktop.systemd1"])
                .args([
                    "/org/freedesktop/systemd1",
                    "org.freedesktop.systemd1.Manager",
                ])
                .args(["StartTransientUnit", "ssa(sv)a(sa(sv))", &name, "fail"])
                .args(["2", "MemoryMax", "t", &spec.mem_bytes.to_string()])
                .args(["MemorySwapMax", "t", "0", "0"])
                .env("XDG_RUNTIME_DIR", runtime_dir()),
            SYSTEMCTL_WAIT,
        );
    made.then_some(name)
}

/// The anonymous bytes in the slice of each of these admitted caps, any user's; `None`
/// where there is no slice or it cannot be read. The ids are found by name, since the
/// process that made a slice may be gone.
#[cfg(target_os = "linux")]
fn cap_slices_anon(ids: &[String]) -> Vec<Option<u64>> {
    let ends: Vec<String> = ids
        .iter()
        .map(|id| format!("-{}.slice", cap_level(id)))
        .collect();
    let mut found = vec![None; ids.len()];
    let mut left = ids.len();
    let mut stack = vec![PathBuf::from("/sys/fs/cgroup/user.slice")];
    while let Some(dir) = stack.pop() {
        if left == 0 {
            break;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            // user-UID.slice, user@UID.service, then slices.
            if !name.ends_with(".slice") && !name.starts_with("user@") {
                continue;
            }
            if let Some(at) = ends.iter().position(|end| name.ends_with(end)) {
                if found[at].is_none() {
                    found[at] = container::anon(&entry.path());
                    left = left.saturating_sub(1);
                }
            } else {
                stack.push(entry.path());
            }
        }
    }
    found
}

/// Stop the slice of a cap that ended, once it is known to be empty. Processes the command
/// left behind keep running, as after any cap, and the slice with its limit stays with them.
fn release_cap_slice(name: &str) {
    let group = Command::new("systemctl")
        .args(["--user", "show", "--property=ControlGroup", "--value", name])
        .env("XDG_RUNTIME_DIR", runtime_dir())
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let Ok(group) = group else { return };
    if !group.status.success() {
        return;
    }
    let group = String::from_utf8_lossy(&group.stdout);
    // A slice without a cgroup holds nothing.
    let group = group.trim();
    if group.is_empty() || empties(Path::new(&format!("/sys/fs/cgroup{group}")), LINGER) {
        systemctl(&["stop", name]);
    }
}

/// Whether it is certain that no process is left in a cgroup and those under it, now or
/// within `wait`: the kernel signals a change of `cgroup.events` as priority data.
fn empties(dir: &Path, wait: Duration) -> bool {
    use std::io::{Read as _, Seek as _};
    use std::os::fd::AsRawFd as _;
    let gone = |e: &io::Error| matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENODEV));
    let events = match std::fs::File::open(dir.join("cgroup.events")) {
        Ok(events) => events,
        Err(e) => return gone(&e),
    };
    let empty = || {
        let mut text = String::new();
        match (&events)
            .rewind()
            .and_then(|()| (&events).read_to_string(&mut text))
        {
            Ok(_) => text.lines().any(|l| l == "populated 0"),
            Err(e) => gone(&e),
        }
    };
    if empty() {
        return true;
    }
    let mut fd = libc::pollfd {
        fd: events.as_raw_fd(),
        events: libc::POLLPRI,
        revents: 0,
    };
    // SAFETY: `fd` is one valid pollfd of an open file.
    unsafe { libc::poll(&mut fd, 1, wait.as_millis() as libc::c_int) };
    empty()
}

/// TERM every process left in the cgroup, KILL them after `grace`, and wait a moment for
/// them to go.
fn drain(cg: &Path, grace: Duration) {
    let left = |sig| {
        let pids = cgroup_procs(cg);
        for &p in &pids {
            send(p, sig);
        }
        !pids.is_empty()
    };
    if !left(libc::SIGTERM) {
        return;
    }
    let end = Instant::now() + grace;
    while Instant::now() < end && !cgroup_procs(cg).is_empty() {
        std::thread::sleep(POLL);
    }
    let end = Instant::now() + SHELL_GRACE;
    while left(libc::SIGKILL) && Instant::now() < end {
        std::thread::sleep(POLL);
    }
}

/// The slice a nested cap joins: [`SLICE_ENV`] as the command sets it, else as this
/// process has it.
fn inherited_slice(envs: &[(OsString, Option<OsString>)]) -> Option<String> {
    let v = match envs.iter().rev().find(|(k, _)| k == SLICE_ENV) {
        Some((_, v)) => v.clone()?,
        None => std::env::var_os(SLICE_ENV)?,
    };
    let v = v.into_string().ok()?;
    valid_slice(&v).then_some(v)
}

/// Where a scope's report file goes: the command's `TMPDIR` when it sets one (a turn's
/// `tmp/`), else this process's.
fn report_dir(envs: &[(OsString, Option<OsString>)]) -> PathBuf {
    envs.iter()
        .rev()
        .find(|(k, _)| k == "TMPDIR")
        .and_then(|(_, v)| v.clone())
        .map(PathBuf::from)
        .filter(|d| d.is_dir())
        .unwrap_or_else(std::env::temp_dir)
}

/// Runs in the scope: keeps the command in the foreground (so a terminal and
/// Ctrl-C work as without the cap), then records the scope's counters before
/// the cgroup goes away.
const INNER: &str = r#"r=$HGL_AI_CAP_REPORT
unset HGL_AI_CAP_REPORT
echo started > "$r"
trap : INT TERM HUP
"$@"
rc=$?
cg=
while IFS= read -r line; do
  case $line in 0::*) cg=/sys/fs/cgroup${line#0::} ;; esac
done < /proc/self/cgroup
{
  echo "rc $rc"
  cat "$cg/memory.events" 2>/dev/null
  { while IFS= read -r line; do echo "local $line"; done < "$cg/memory.events.local"; } 2>/dev/null
  printf 'peak '
  cat "$cg/memory.peak" 2>/dev/null || echo
} >> "$r"
exit $rc
"#;

/// A command prepared to run under a cap.
///
/// The wrapped [`Command`]'s program, arguments, environment changes and
/// working directory are carried over; its stdio settings cannot be read back,
/// so set them here. `env_clear`, `pre_exec`, user and group settings are not
/// carried over.
pub struct CapCommand {
    spec: CapSpec,
    method: Method,
    program: OsString,
    args: Vec<OsString>,
    envs: Vec<(OsString, Option<OsString>)>,
    cwd: Option<PathBuf>,
    stdin: Option<Stdio>,
    stdout: Option<Stdio>,
    stderr: Option<Stdio>,
    slice: Option<String>,
    slice_cpus: Option<u32>,
    /// The slice of an admitted cap ([`run_admitted`]).
    cap_slice: Option<String>,
    /// The slice is the command's recorded container ([`container`]): `systemd-run`
    /// makes it, and the recorder empties and stops it.
    container_slice: bool,
    /// The scope's unit name, a recorded command's container ([`container`]).
    unit: Option<String>,
    group: bool,
    session: bool,
    /// The session is a recorded command's container ([`CapCommand::container_session`]).
    drain_session: bool,
}

impl CapCommand {
    /// Wrap `cmd` with the detected [`Method`].
    pub fn new(spec: CapSpec, cmd: &Command) -> CapCommand {
        CapCommand {
            spec,
            method: Method::detect(),
            program: cmd.get_program().to_owned(),
            args: cmd.get_args().map(OsStr::to_owned).collect(),
            envs: cmd
                .get_envs()
                .map(|(k, v)| (k.to_owned(), v.map(OsStr::to_owned)))
                .collect(),
            cwd: cmd.get_current_dir().map(Path::to_path_buf),
            stdin: None,
            stdout: None,
            stderr: None,
            slice: None,
            slice_cpus: None,
            cap_slice: None,
            container_slice: false,
            unit: None,
            group: false,
            session: false,
            drain_session: false,
        }
    }

    /// [`Method::Scope`]: run in the transient slice `name` (see [`turn_slice`]), limited to
    /// the spec's memory, which the command's tree joins with its own caps ([`SLICE_ENV`]).
    /// The slice is stopped when the run ends. Ignored by [`Method::Rlimit`].
    pub fn slice(mut self, name: impl Into<String>) -> CapCommand {
        self.slice = Some(name.into());
        self
    }

    /// Limit the slice of [`CapCommand::slice`] to this many cores' time (hgl-ai#3051),
    /// shared by the command and every cap inside it. `None` sets no limit.
    pub fn slice_cpus(mut self, cpus: Option<u32>) -> CapCommand {
        self.slice_cpus = cpus;
        self
    }

    /// [`Method::Scope`]: run in the slice `name`, a recorded command's container
    /// ([`container::record_slice`]), which the command's tree joins with its own caps
    /// ([`SLICE_ENV`]). `systemd-run` makes it with the scope; no limit is set on it, and
    /// it is left for the recorder to empty and stop. Ignored by [`Method::Rlimit`].
    pub fn container_slice(mut self, name: impl Into<String>) -> CapCommand {
        self.slice = Some(name.into());
        self.container_slice = true;
        self
    }

    /// [`Method::Scope`]: the scope's unit name and the slice it is in, a recorded
    /// command's container ([`container::record_scope`]). Ignored by [`Method::Rlimit`].
    pub fn container_scope(
        mut self,
        unit: impl Into<String>,
        slice: impl Into<String>,
    ) -> CapCommand {
        self.unit = Some(unit.into());
        self.slice = Some(slice.into());
        self.container_slice = true;
        self
    }

    /// Start the command as the leader of a new process group; the tree's signals also go
    /// to the group.
    pub fn process_group(mut self) -> CapCommand {
        self.group = true;
        self
    }

    /// Detach an unattended command from the controlling terminal while retaining
    /// process-group cleanup. Apply this to the actual cap child for both methods.
    pub fn new_session(mut self) -> Self {
        self.session = true;
        self.group = true;
        self
    }

    /// [`CapCommand::new_session`] for a recorded command's container ([`container`]):
    /// when the command exits, before it is reaped (its pid, and so its session id, still
    /// its own), every process left in its session is signalled: TERM, the grace, KILL.
    pub fn container_session(mut self) -> Self {
        self.drain_session = true;
        self.new_session()
    }

    /// Use `method` instead of the detected one.
    pub fn method(mut self, method: Method) -> CapCommand {
        self.method = method;
        self
    }

    pub fn stdin(mut self, s: impl Into<Stdio>) -> CapCommand {
        self.stdin = Some(s.into());
        self
    }

    pub fn stdout(mut self, s: impl Into<Stdio>) -> CapCommand {
        self.stdout = Some(s.into());
        self
    }

    pub fn stderr(mut self, s: impl Into<Stdio>) -> CapCommand {
        self.stderr = Some(s.into());
        self
    }

    pub fn spec(&self) -> &CapSpec {
        &self.spec
    }

    pub fn get_method(&self) -> Method {
        self.method
    }

    /// Start the command. The caller then calls [`CapChild::wait`], which
    /// enforces the time limit and, for [`Method::Rlimit`], the watchdog.
    pub fn spawn(self) -> io::Result<CapChild> {
        let mut report = None;
        let mut own_slice = None;
        let mut cmd = match self.method {
            Method::Scope => {
                let file = tempfile::Builder::new()
                    .prefix("hgl-ai-cap-")
                    .tempfile_in(report_dir(&self.envs))?;
                let join_slice = match &self.slice {
                    _ if self.cap_slice.is_some() => self.cap_slice.clone(),
                    // A recorded command's container: it runs there or not at all.
                    Some(s) if self.container_slice => {
                        if !valid_slice(s) {
                            return Err(io::Error::other(format!(
                                "{PREFIX}: not a slice name: {s}"
                            )));
                        }
                        Some(s.clone())
                    }
                    Some(s) if valid_slice(s) && make_slice(s, &self.spec, self.slice_cpus) => {
                        own_slice = Some(s.clone());
                        Some(s.clone())
                    }
                    Some(s) => {
                        eprintln!(
                            "{PREFIX}: could not make the slice {s}; the command runs in a scope of its own, and caps inside it are not held to its limit"
                        );
                        None
                    }
                    None => inherited_slice(&self.envs),
                };
                let mut c = Command::new("systemd-run");
                c.args(["--user", "--scope", "--quiet", "--collect"])
                    .args(scope_probe().unwrap_or_default());
                if let Some(s) = &join_slice {
                    c.arg(format!("--slice={s}"));
                }
                if let Some(u) = &self.unit {
                    c.arg(format!("--unit={u}"));
                }
                c.arg(format!("--property=MemoryMax={}", self.spec.mem_bytes))
                    .args([
                        "--property=MemorySwapMax=0",
                        "--property=OOMPolicy=stop",
                        "--",
                        "/bin/sh",
                        "-c",
                        INNER,
                    ])
                    .arg(PREFIX)
                    .arg(&self.program)
                    .args(&self.args)
                    .env("XDG_RUNTIME_DIR", runtime_dir())
                    .env(REPORT_ENV, file.path());
                report = Some(file);
                c
            }
            Method::Rlimit => {
                let mut c = Command::new(&self.program);
                c.args(&self.args);
                let limit = self.spec.mem_bytes;
                if self.spec.address_limit {
                    // SAFETY: the closure only calls getrlimit/setrlimit, which are async-signal-safe.
                    unsafe {
                        c.pre_exec(move || limit_address_space(limit));
                    }
                }
                c
            }
        };
        for (k, v) in &self.envs {
            match v {
                Some(v) => cmd.env(k, v),
                None => cmd.env_remove(k),
            };
        }
        if let Some(s) = &self.cap_slice {
            cmd.env(SLICE_ENV, s);
        } else if let Some(s) = &own_slice {
            // The tree's own caps join the turn's slice.
            cmd.env(SLICE_ENV, s);
        } else if self.method == Method::Scope
            && self.container_slice
            && self.unit.is_none()
            && let Some(s) = &self.slice
        {
            // And a recorded command's container slice.
            cmd.env(SLICE_ENV, s);
        }
        if self.session {
            // SAFETY: setsid is async-signal-safe and called only in the child.
            unsafe {
                cmd.pre_exec(|| {
                    if libc::setsid() < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        } else if self.group {
            cmd.process_group(0);
        }
        if let Some(d) = &self.cwd {
            cmd.current_dir(d);
        }
        if let Some(s) = self.stdin {
            cmd.stdin(s);
        }
        if let Some(s) = self.stdout {
            cmd.stdout(s);
        }
        if let Some(s) = self.stderr {
            cmd.stderr(s);
        }
        let child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                if let Some(s) = &own_slice {
                    remove_slice(s);
                }
                return Err(e);
            }
        };
        let pgid = self.group.then(|| child.id());
        Ok(CapChild {
            child,
            spec: self.spec,
            method: self.method,
            report,
            started: Instant::now(),
            stop: Arc::new(AtomicBool::new(false)),
            slice: own_slice,
            cap_slice: self.cap_slice,
            pgid,
            session: self.drain_session,
            #[cfg(target_os = "macos")]
            step_tree: None,
        })
    }
}

fn limit_address_space(bytes: u64) -> io::Result<()> {
    let mut cur = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `cur` is a valid rlimit to write into.
    if unsafe { libc::getrlimit(libc::RLIMIT_AS, &mut cur) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let want = libc::rlim_t::try_from(bytes).unwrap_or(libc::RLIM_INFINITY);
    let v = if cur.rlim_max != libc::RLIM_INFINITY && cur.rlim_max < want {
        cur.rlim_max
    } else {
        want
    };
    let new = libc::rlimit {
        rlim_cur: v,
        rlim_max: v,
    };
    // SAFETY: `new` is a valid rlimit.
    if unsafe { libc::setrlimit(libc::RLIMIT_AS, &new) } != 0 && cfg!(target_os = "linux") {
        // macOS accepts but does not enforce RLIMIT_AS on some versions; the watchdog covers it.
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Ends a capped run early from another thread: TERM to the tree, KILL after the grace.
#[derive(Debug, Clone)]
pub struct Stopper(Arc<AtomicBool>);

impl Stopper {
    pub fn stop(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// A running capped command.
pub struct CapChild {
    child: Child,
    spec: CapSpec,
    method: Method,
    report: Option<tempfile::NamedTempFile>,
    started: Instant,
    stop: Arc<AtomicBool>,
    /// The turn slice this run made, stopped when it ends.
    slice: Option<String>,
    /// The slice of an admitted cap.
    cap_slice: Option<String>,
    pgid: Option<u32>,
    /// It leads a session that is a recorded command's container: what is left in it is
    /// signalled when it exits, before it is reaped.
    session: bool,
    #[cfg(target_os = "macos")]
    step_tree: Option<procs::macos::StepTree>,
}

/// How a capped run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapOutcome {
    /// The status to report: the command's own, or 137/143 when a limit or a stop ended it.
    pub status: i32,
    /// The command's own status (128 + signal when a signal ended it).
    pub command_status: i32,
    pub method: Method,
    pub memory_limit: bool,
    pub time_limit: bool,
    /// Ended by [`Stopper::stop`].
    pub stopped: bool,
    /// KILL was needed after TERM and the grace.
    pub killed: bool,
    /// Processes killed for memory: by the kernel (scope) or the watchdog (rlimit). In a
    /// scope it is 0 when the limit is known only from a SIGKILL at the peak.
    pub oom_kills: u64,
    /// The scope hit its own memory constraint (memory.events.local oom).
    pub local_oom: bool,
    /// The scope reporter returned its own victim count, including an explicit zero.
    pub scope_kills_reported: bool,
    /// Peak memory of the tree, when measured: the cgroup's `memory.peak`, or the
    /// watchdog's highest sample.
    pub peak_bytes: Option<u64>,
    /// `false` when `systemd-run` failed before the command started.
    pub started: bool,
    /// A TERM, INT or HUP received by [`run`] was forwarded to the command.
    pub forwarded: bool,
}

impl CapOutcome {
    /// A global OOM also increments oom_kill in the victim's cgroup.
    /// Attribute the kill to this cap only with evidence of local pressure.
    pub fn step_memory(
        &self,
        slice: Option<&container::StepSlice>,
        limit: u64,
    ) -> (StepMemory, Option<u64>) {
        let (events, peak) = slice.map(container::StepSlice::memory).unwrap_or_default();
        (
            self.classify_memory(&parse_report(&events), peak, limit),
            self.peak_bytes.max(peak),
        )
    }

    fn classify_memory(&self, slice: &Report, peak: Option<u64>, limit: u64) -> StepMemory {
        if self.method == Method::Scope && !self.stopped && !self.time_limit {
            let near = self
                .peak_bytes
                .max(peak)
                .is_some_and(|p| p.saturating_add(peak_slack(limit)) >= limit);
            if self.oom_kills > 0 || slice.oom_kills > 0 || slice.group_kills > 0 {
                return if self.local_oom || slice.local_oom {
                    StepMemory::Limit
                } else if self.oom_kills == 0
                    && (self.command_status == 0 || (self.scope_kills_reported && slice.oom))
                {
                    // Preserve a handled nested failure. For a failed command,
                    // an earlier nested OOM cannot clear the scope when the
                    // reporter itself may have been a later host victim.
                    StepMemory::Within
                } else {
                    StepMemory::HostOom
                };
            }
            if self.command_status == STATUS_KILL && near {
                return StepMemory::Limit;
            }
        }
        if self.memory_limit {
            StepMemory::Limit
        } else {
            StepMemory::Within
        }
    }

    pub fn limit_reached(&self) -> bool {
        self.memory_limit || self.time_limit
    }

    /// The stderr lines that describe a reached limit (empty for a normal run).
    pub fn report(&self, spec: &CapSpec) -> Vec<String> {
        let mut out = Vec::new();
        let size = format_size(spec.mem_bytes);
        if self.memory_limit {
            out.push(match self.method {
                Method::Scope if self.oom_kills > 0 => format!(
                    "{PREFIX}: the {size} memory limit was reached; the kernel killed {} process(es) of this command (exit status {})",
                    self.oom_kills, self.status
                ),
                Method::Scope => format!(
                    "{PREFIX}: the {size} memory limit was reached; the kernel killed this command at a peak of {} (exit status {})",
                    self.peak_bytes.map(format_size).unwrap_or_else(|| "unknown".into()),
                    self.status
                ),
                Method::Rlimit => format!(
                    "{PREFIX}: the {size} memory limit was reached (sampled resident total {}); killed {} process(es) of this command (exit status {})",
                    self.peak_bytes.map(format_size).unwrap_or_else(|| "unknown".into()),
                    self.oom_kills,
                    self.status
                ),
            });
        }
        if self.time_limit {
            let t = spec.time.map(format_duration).unwrap_or_default();
            out.push(if self.killed {
                format!(
                    "{PREFIX}: the {t} time limit was reached; the command did not stop within {} of TERM and was killed (exit status {})",
                    format_duration(spec.kill_after),
                    self.status
                )
            } else {
                format!("{PREFIX}: the {t} time limit was reached; sent TERM to the command (exit status {})", self.status)
            });
        }
        if !self.started {
            out.push(format!(
                "{PREFIX}: systemd-run did not start the command (exit status {})",
                self.status
            ));
        }
        out
    }

    /// `peak N of SIZE`, when the peak was measured.
    pub fn peak_line(&self, spec: &CapSpec) -> Option<String> {
        let sampled = if self.method == Method::Rlimit {
            " (sampled)"
        } else {
            ""
        };
        self.peak_bytes.map(|p| {
            format!(
                "{PREFIX}: peak {} of {}{sampled}",
                format_size(p),
                format_size(spec.mem_bytes)
            )
        })
    }
}

#[derive(Clone, Copy)]
enum Phase {
    Running,
    Term(Instant),
    Kill(Instant),
}

// Start the grace only after the entire signal operation, including process discovery.
fn term_phase(send_term: impl FnOnce(), now: impl FnOnce() -> Instant) -> Phase {
    send_term();
    Phase::Term(now())
}

// A profiled wait error keeps the durable record for takeover. Do not
// block the fence on an unkillable leader or leave workers unsignalled.
#[cfg(target_os = "macos")]
impl Drop for CapChild {
    fn drop(&mut self) {
        if let Some(tree) = self.step_tree.take() {
            if matches!(exited_unreaped(self.id()), Ok(false)) {
                let _ = self.child.kill();
            }
            // Recovery has a bounded KILL budget of its own. Reap only
            // if ready, even when the leader is still outside the profile.
            if let Err(e) = tree.recover(None) {
                eprintln!("builder profile cleanup failed: {e}");
            }
            let _ = self.child.try_wait();
        }
    }
}

impl CapChild {
    /// The launcher applied this marker to the command's inherited profile.
    #[cfg(target_os = "macos")]
    pub fn track_step(&mut self, tree: procs::macos::StepTree) {
        assert!(self.session && self.method == Method::Rlimit);
        self.step_tree = Some(tree);
    }

    /// Reap just this step, including the children it waited for. The
    /// daemon-wide RUSAGE_CHILDREN would count concurrently reaped peers.
    /// On lost visibility, pause admission and keep supervising until empty.
    /// Retry retirement after reaping until the caller removes the record.
    #[cfg(target_os = "macos")]
    pub fn wait_profile(
        self,
        mut pause: impl FnMut(&procs::macos::IncompleteCensus),
        retire: impl FnMut() -> bool,
    ) -> io::Result<(CapOutcome, Duration)> {
        let started = self.started;
        let time = self.spec.time;
        self.supervise_profile(
            |now| time.is_some_and(|t| now - started >= t),
            procs::macos::StepTree::sample,
            Some(&mut pause),
            retire,
        )
    }

    #[cfg(target_os = "macos")]
    fn supervise_profile(
        mut self,
        mut expired: impl FnMut(Instant) -> bool,
        mut sweep: impl FnMut(&procs::macos::StepTree, u32) -> procs::macos::Sample,
        mut pause: Option<&mut dyn FnMut(&procs::macos::IncompleteCensus)>,
        mut retire: impl FnMut() -> bool,
    ) -> io::Result<(CapOutcome, Duration)> {
        let pid = self.id();
        // Keep the leader unreaped until the last complete census. The
        // same watchdog covers normal execution and cleanup of leftovers.
        let mut out = CapOutcome {
            status: 0,
            command_status: 0,
            method: self.method,
            memory_limit: false,
            time_limit: false,
            stopped: false,
            killed: false,
            oom_kills: 0,
            local_oom: false,
            scope_kills_reported: false,
            peak_bytes: None,
            started: true,
            forwarded: false,
        };
        let mut term = None;
        let mut kill = procs::macos::KillGrace::default();
        let mut census = procs::macos::IncompleteCensus::default();
        let mut lost = None;
        let mut next = Instant::now();
        let mut reaped = None;
        let mut delay = false;
        let (status, cpu) = loop {
            if delay {
                std::thread::sleep(POLL);
            }
            delay = true;
            if let Some(result) = reaped {
                // Once wait4 frees the PID and unlink may have removed one
                // marker, retry only the record removal.
                if retire() {
                    break result;
                }
                continue;
            }
            let tree = self.step_tree.as_ref().expect("profiled step");
            let exited = exited_unreaped(pid)?;
            let now = Instant::now();
            if !exited
                && term.is_none()
                && !kill.started()
                && now < next
                && !self.stop.load(Ordering::SeqCst)
                && !expired(now)
            {
                continue;
            }
            let mut sample = sweep(tree, pid);
            if !exited {
                sample.add_rss(procs::get(pid).map(|p| p.rss), procs::macos::Gap::LeaderRss);
            }
            if sample.rss > 0 {
                out.peak_bytes = out.peak_bytes.max(Some(sample.rss));
            }
            let overdue = kill.overdue(self.started.elapsed());
            let cleaning_up = lost.is_some();
            if let Some(gap) = census.observe(&sample, overdue, !exited)? {
                let Some(pause) = &mut pause else {
                    // Startup probes have no job or reservation to retain.
                    return Err(io::Error::other(gap));
                };
                if lost.is_none() || gap.sweep_error().is_some() {
                    lost = Some(gap);
                }
                // Retry stale ledger publication even if the cause is unchanged
                // and the outgoing builder no longer has a heartbeat.
                pause(lost.as_ref().expect("observed census loss"));
            }
            if sample.complete() {
                next = now + SAMPLE;
            } else {
                // Retry a fork/exit race on the next poll. Never keep
                // running indefinitely on a lower bound.
                next = now;
            }
            let now = Instant::now();
            // A cleanup delay cannot create a new timeout or erase a
            // limit already observed while the step was running.
            if !cleaning_up && !out.limit_reached() && !out.stopped {
                if self.stop.load(Ordering::SeqCst) {
                    out.stopped = true;
                } else if expired(now) {
                    out.time_limit = true;
                } else if sample.rss > self.spec.mem_bytes {
                    out.memory_limit = true;
                    out.oom_kills = sample.members.len() as u64 + u64::from(!exited);
                }
            }
            if exited && sample.complete() && sample.members.is_empty() {
                self.step_tree = None;
                reaped = Some(Self::reap_profile(pid)?);
                delay = false;
                continue;
            }
            if lost.is_some() || exited || out.stopped || out.time_limit || out.memory_limit {
                let since = *term.get_or_insert(now);
                let sig = if lost.is_some()
                    || sample.rss > self.spec.mem_bytes
                    || now.duration_since(since) >= self.spec.kill_after
                    || kill.started()
                {
                    kill.record(self.started.elapsed(), !exited, sample.members.len());
                    out.killed = out.stopped || out.time_limit;
                    libc::SIGKILL
                } else {
                    libc::SIGTERM
                };
                if !exited {
                    send(pid, sig);
                }
                sample.signal(sig);
            }
        };
        if let Some(gap) = lost
            && !out.limit_reached()
        {
            return Err(io::Error::other(gap));
        }
        out.command_status = status_code(ExitStatus::from_raw(status));
        out.status = final_status(&out);
        Ok((out, cpu))
    }

    #[cfg(target_os = "macos")]
    fn reap_profile(pid: u32) -> io::Result<(i32, Duration)> {
        let mut status = 0;
        // SAFETY: wait4 writes only to these two outputs. This unreaped
        // child belongs to us and no other waiter holds it.
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        loop {
            if unsafe { libc::wait4(pid as i32, &mut status, 0, &mut usage) } == pid as i32 {
                break;
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
        let duration = |t: libc::timeval| {
            Duration::from_secs(t.tv_sec.max(0) as u64)
                + Duration::from_micros(t.tv_usec.max(0) as u64)
        };
        Ok((status, duration(usage.ru_utime) + duration(usage.ru_stime)))
    }

    pub fn id(&self) -> u32 {
        self.child.id()
    }

    pub fn method(&self) -> Method {
        self.method
    }

    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.child.stdin.take()
    }

    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout.take()
    }

    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.child.stderr.take()
    }

    pub fn stopper(&self) -> Stopper {
        Stopper(self.stop.clone())
    }

    /// The process group the command leads ([`CapCommand::process_group`]).
    pub fn pgid(&self) -> Option<u32> {
        self.pgid
    }

    /// The turn slice this run made ([`CapCommand::slice`]), if it could.
    pub fn slice(&self) -> Option<&str> {
        self.slice.as_deref()
    }

    /// Block until the command ends, enforcing the time limit, the stop request
    /// and (for [`Method::Rlimit`]) the memory watchdog.
    pub fn wait(self) -> io::Result<CapOutcome> {
        self.wait_with_signals(None)
    }

    fn wait_with_signals(self, signals: Option<&AtomicU32>) -> io::Result<CapOutcome> {
        let started = self.started;
        let time = self.spec.time;
        self.supervise(signals, |now| time.is_some_and(|t| now - started >= t))
    }

    /// Wait using the caller's hard deadline for the time limit. The TERM grace
    /// and process polling still use the monotonic system clock.
    pub fn wait_with_deadline(
        self,
        expired: impl FnMut(Instant) -> bool,
    ) -> io::Result<CapOutcome> {
        self.supervise(None, expired)
    }

    /// Supply elapsed time for the time limit in a process test.
    #[cfg(feature = "integration-tests")]
    #[doc(hidden)]
    pub fn wait_with_time_limit_clock(
        self,
        mut elapsed: impl FnMut(Instant) -> Duration,
    ) -> io::Result<CapOutcome> {
        let time = self.spec.time;
        self.wait_with_deadline(|now| time.is_some_and(|t| elapsed(now) >= t))
    }

    fn supervise(
        mut self,
        signals: Option<&AtomicU32>,
        mut expired: impl FnMut(Instant) -> bool,
    ) -> io::Result<CapOutcome> {
        #[cfg(target_os = "macos")]
        if self.step_tree.is_some() {
            return self
                .supervise_profile(expired, procs::macos::StepTree::sample, None, || true)
                .map(|(out, _)| out);
        }
        let me = self.child.id();
        let mut phase = Phase::Running;
        let mut time_limit = false;
        let mut stopped = false;
        let mut memory_limit = false;
        let mut forwarded = false;
        let mut watchdog_kills = 0u64;
        let mut peak: Option<u64> = None;
        let mut next_sample = Instant::now();
        // The scope's cgroup, or the turn slice's that holds it and the tree's own caps.
        let mut scope_cg: Option<PathBuf> = None;
        let status = loop {
            if self.session {
                // A session's leader is reaped only here, once it has exited and its
                // session is drained: unreaped, it holds its pid and so its session id,
                // and every process in the session is this command's (docs/build.md
                // BUILD-19, hgl-ai#778 r3 7180 F1).
                if exited_unreaped(me)? {
                    drain_session(me, self.spec.kill_after);
                    break self.child.wait()?;
                }
            } else if let Some(status) = self.child.try_wait()? {
                break status;
            }
            let now = Instant::now();
            if self.method == Method::Scope && scope_cg.is_none() {
                scope_cg = scope_cgroup(me).map(|cg| {
                    match self.slice.as_ref().or(self.cap_slice.as_ref()) {
                        Some(s) => slice_of(&cg, s).unwrap_or(cg),
                        None => cg,
                    }
                });
            }
            if let Some(flags) = signals {
                for sig in take_signals(flags) {
                    forwarded = true;
                    signal_tree(me, scope_cg.as_deref(), sig, None, self.pgid);
                }
            }
            match phase {
                Phase::Running => {
                    let over_time = expired(now);
                    let stop = self.stop.load(Ordering::SeqCst);
                    if over_time || stop {
                        time_limit = over_time;
                        stopped = !over_time;
                        phase = term_phase(
                            || signal_tree(me, scope_cg.as_deref(), libc::SIGTERM, None, self.pgid),
                            Instant::now,
                        );
                    } else if self.method == Method::Rlimit && now >= next_sample {
                        next_sample = now + SAMPLE;
                        let (members, rss) = tree_rss(me);
                        if rss > 0 {
                            peak = Some(peak.unwrap_or(0).max(rss));
                        }
                        if rss > self.spec.mem_bytes {
                            // Like the kernel at a cgroup limit: KILL, no grace. The Kill
                            // phase repeats it until the tree is gone.
                            memory_limit = true;
                            watchdog_kills = members.len() as u64;
                            phase = Phase::Kill(now);
                        }
                    }
                }
                Phase::Term(since) => {
                    if now.duration_since(since) >= self.spec.kill_after {
                        phase = Phase::Kill(now);
                    }
                }
                Phase::Kill(_) => {}
            }
            if let Phase::Kill(since) = phase {
                // The scope's inner shell is spared for a moment so it can record the counters.
                let spare = (self.method == Method::Scope
                    && now.duration_since(since) < SHELL_GRACE)
                    .then_some(me);
                signal_tree(me, scope_cg.as_deref(), libc::SIGKILL, spare, self.pgid);
            }
            std::thread::sleep(POLL);
        };
        let command_status = status_code(status);
        let killed = matches!(phase, Phase::Kill(_)) && (time_limit || stopped);
        let mut outcome = CapOutcome {
            status: command_status,
            command_status,
            method: self.method,
            memory_limit,
            time_limit,
            stopped,
            killed,
            oom_kills: watchdog_kills,
            local_oom: false,
            scope_kills_reported: false,
            peak_bytes: peak,
            started: true,
            forwarded,
        };
        if let Some(file) = &self.report {
            let text = read_limited(file.path(), SMALL_READ).unwrap_or_default();
            let r = scope_report(&text);
            outcome.started = r.started;
            outcome.peak_bytes = r.peak;
            outcome.local_oom = r.local_oom;
            outcome.scope_kills_reported = r.local_kills_reported;
            if scope_memory_limit(&r, &outcome, self.spec.mem_bytes) {
                outcome.memory_limit = true;
                outcome.oom_kills = r.oom_kills.max(r.group_kills);
            }
        }
        if let (Some(_), Some(cg)) = (&self.slice, &scope_cg) {
            // The turn's peak counts the caps it ran too.
            let slice_peak = read_limited(cg.join("memory.peak"), SMALL_READ)
                .ok()
                .and_then(|t| t.trim().parse::<u64>().ok());
            outcome.peak_bytes = outcome.peak_bytes.max(slice_peak);
            // What is left in the slice goes as at a stop: TERM, the grace, KILL.
            drain(cg, self.spec.kill_after);
        }
        if let Some(s) = &self.slice {
            remove_slice(s);
        }
        if let Some(name) = &self.cap_slice {
            release_cap_slice(name);
        }
        outcome.status = final_status(&outcome);
        Ok(outcome)
    }
}

fn final_status(o: &CapOutcome) -> i32 {
    if o.memory_limit {
        if [STATUS_KILL, STATUS_TERM].contains(&o.command_status) {
            o.command_status
        } else {
            STATUS_KILL
        }
    } else if o.time_limit || o.stopped {
        if o.killed { STATUS_KILL } else { STATUS_TERM }
    } else {
        o.command_status
    }
}

fn status_code(s: ExitStatus) -> i32 {
    s.code()
        .or_else(|| s.signal().map(|n| 128 + n))
        .unwrap_or(1)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepMemory {
    Within,
    Limit,
    HostOom,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Report {
    oom: bool,
    local_oom: bool,
    local_kills_reported: bool,
    started: bool,
    /// Processes the kernel killed for memory: `oom_kill`, the larger of `memory.events`
    /// and `memory.events.local`.
    oom_kills: u64,
    /// `oom_group_kill`, likewise.
    group_kills: u64,
    peak: Option<u64>,
}

/// Parse what the scope's inner shell wrote: `started`, `rc N`, the cgroup's
/// `memory.events` lines, the same of `memory.events.local` prefixed `local `, and
/// `peak N`.
fn parse_report(text: &str) -> Report {
    let mut r = Report::default();
    for line in text.lines() {
        let local = line.starts_with("local ");
        let line = line.strip_prefix("local ").unwrap_or(line);
        let (k, v) = line.split_once(' ').unwrap_or((line, ""));
        let n = || v.trim().parse::<u64>().unwrap_or(0);
        match k {
            "started" => r.started = true,
            "oom" => {
                r.oom |= n() > 0;
                r.local_oom |= local && n() > 0;
            }
            "oom_kill" => r.oom_kills = r.oom_kills.max(n()),
            "oom_group_kill" => r.group_kills = r.group_kills.max(n()),
            "peak" => r.peak = v.trim().parse().ok(),
            _ => {}
        }
    }
    r
}

// A scope may contain another capped command. When local counters
// exist, only the scope's own victims belong to this command.
fn scope_report(text: &str) -> Report {
    let mut report = parse_report(text);
    for line in text.lines() {
        if let Some(count) = line.strip_prefix("local oom_kill ")
            && let Ok(kills) = count.trim().parse()
        {
            report.oom_kills = kills;
            report.local_kills_reported = true;
        } else if let Some(count) = line.strip_prefix("local oom_group_kill ") {
            report.group_kills = count.trim().parse().unwrap_or(report.group_kills);
        }
    }
    report
}

/// How far below the limit a peak may be and still count as reaching it: the kernel
/// charges and fails in pages and huge pages, so `memory.peak` of a tree killed at the
/// limit can sit just under `MemoryMax`.
fn peak_slack(limit: u64) -> u64 {
    (limit / 100).clamp(2 << 20, 64 << 20)
}

/// Whether a scope run reached its memory limit: the kernel counted an OOM kill (of a
/// process or a group), or the command died of SIGKILL, not sent by the cap, with its
/// peak at the limit (the kill is counted in `memory.events` after the victim is
/// signalled, so the inner shell can read the counters before the count lands).
fn scope_memory_limit(r: &Report, o: &CapOutcome, limit: u64) -> bool {
    if r.oom_kills > 0 || r.group_kills > 0 {
        return true;
    }
    let killed_by_us = o.time_limit || o.stopped;
    o.command_status == STATUS_KILL
        && !killed_by_us
        && r.peak
            .is_some_and(|p| p.saturating_add(peak_slack(limit)) >= limit)
}

fn cgroup_of(pid: &str) -> Option<String> {
    let text = read_limited(format!("/proc/{pid}/cgroup"), SMALL_READ).ok()?;
    text.lines()
        .find_map(|l| l.strip_prefix("0::"))
        .map(str::to_string)
}

/// The scope cgroup directory of the child, once `systemd-run` has moved it there.
fn scope_cgroup(pid: u32) -> Option<PathBuf> {
    let theirs = cgroup_of(&pid.to_string())?;
    let ours = cgroup_of("self");
    (theirs.ends_with(".scope") && Some(&theirs) != ours.as_ref())
        .then(|| PathBuf::from(format!("/sys/fs/cgroup{theirs}")))
}

/// The slice directory `name` that holds the scope cgroup `scope`.
fn slice_of(scope: &Path, name: &str) -> Option<PathBuf> {
    let parent = scope.parent()?;
    (parent.file_name()? == name).then(|| parent.to_path_buf())
}

/// The processes of a cgroup and of every cgroup under it (a slice holds none itself).
fn cgroup_procs(dir: &Path) -> Vec<u32> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    let mut seen = 0;
    while let Some(d) = stack.pop() {
        seen += 1;
        if seen > 4096 {
            break;
        }
        if let Ok(text) = read_limited(d.join("cgroup.procs"), LIST_READ) {
            out.extend(text.lines().filter_map(|l| l.trim().parse::<u32>().ok()));
        }
        if let Ok(rd) = std::fs::read_dir(&d) {
            stack.extend(
                rd.flatten()
                    .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                    .map(|e| e.path()),
            );
        }
    }
    out
}

/// Whether child `pid` has exited, without reaping it.
fn exited_unreaped(pid: u32) -> io::Result<bool> {
    let id: libc::id_t = pid;
    loop {
        // SAFETY: a zeroed siginfo_t is valid; waitid only writes it, and WNOWAIT leaves
        // the child to be reaped.
        let (r, exited) = unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            let r = libc::waitid(
                libc::P_PID,
                id,
                &mut info,
                libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
            );
            #[cfg(target_os = "macos")]
            let exited = info.si_pid;
            #[cfg(not(target_os = "macos"))]
            let exited = info.si_pid();
            (r, exited)
        };
        if r == 0 {
            return Ok(exited != 0);
        }
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::EINTR) {
            return Err(e);
        }
    }
}

/// TERM to every live process in session `sid` but its leader, KILL to those left after
/// `grace`. The caller holds the leader unreaped, so the session is its own.
fn drain_session(sid: u32, grace: Duration) {
    let members = || -> Vec<procs::Process> {
        procs::list()
            .into_iter()
            .filter(|p| p.pid != sid && !p.zombie)
            .filter_map(|p| procs::Process::open(p.pid).ok())
            .filter(|h| h.session().is_ok_and(|s| s == sid))
            .collect()
    };
    let first = members();
    if first.is_empty() {
        return;
    }
    for p in &first {
        let _ = p.signal(libc::SIGTERM);
    }
    let end = Instant::now() + grace;
    while Instant::now() < end && !members().is_empty() {
        std::thread::sleep(POLL);
    }
    let end = Instant::now() + SHELL_GRACE;
    loop {
        let left = members();
        if left.is_empty() || Instant::now() >= end {
            break;
        }
        for p in &left {
            let _ = p.signal(libc::SIGKILL);
        }
        std::thread::sleep(POLL);
    }
}

fn send(pid: u32, sig: libc::c_int) {
    if let Ok(p) = libc::pid_t::try_from(pid) {
        // SAFETY: kill has no memory-safety preconditions.
        unsafe {
            libc::kill(p, sig);
        }
    }
}

/// Signal every process of the tree: the cgroup's members (the scope, or the turn slice
/// with every scope in it), the child's descendants, and its process group. `spare` is
/// left alone (and with it the group, which it leads).
fn signal_tree(
    root: u32,
    cgroup: Option<&Path>,
    sig: libc::c_int,
    spare: Option<u32>,
    pgid: Option<u32>,
) {
    let mut pids: HashSet<u32> = descendants(root).into_iter().collect();
    if let Some(dir) = cgroup {
        pids.extend(cgroup_procs(dir));
    }
    // Signal the root before its children so a parent that traps SIGTERM receives it
    // before a child's death can race the trap (hgl-ai#1961).
    if Some(root) != spare && pids.remove(&root) {
        send(root, sig);
    }
    for pid in pids {
        if Some(pid) != spare {
            send(pid, sig);
        }
    }
    if spare.is_none()
        && let Some(g) = pgid.and_then(|g| libc::pid_t::try_from(g).ok())
    {
        // SAFETY: killpg has no memory-safety preconditions.
        unsafe {
            libc::killpg(g, sig);
        }
    }
}

/// `pid -> (ppid, resident bytes)` for every process visible here.
fn process_table() -> HashMap<u32, (u32, u64)> {
    procs::list()
        .into_iter()
        .map(|p| (p.pid, (p.ppid, p.rss)))
        .collect()
}

fn descendants_in(table: &HashMap<u32, (u32, u64)>, root: u32) -> Vec<u32> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for (&pid, &(ppid, _)) in table {
        children.entry(ppid).or_default().push(pid);
    }
    let mut out = vec![root];
    let mut i = 0;
    while i < out.len() {
        if let Some(c) = children.get(&out[i]) {
            out.extend(c.iter().copied().filter(|p| *p != root));
        }
        i += 1;
    }
    out
}

fn descendants(root: u32) -> Vec<u32> {
    descendants_in(&process_table(), root)
}

/// The tree's members and their summed resident memory.
fn tree_rss(root: u32) -> (Vec<u32>, u64) {
    let table = process_table();
    let members = descendants_in(&table, root);
    let rss = members
        .iter()
        .filter_map(|p| table.get(p))
        .map(|(_, r)| r)
        .sum();
    (members, rss)
}

/// Signals received by [`run`] while the command runs, as a bit per signal number.
static RECEIVED: AtomicU32 = AtomicU32::new(0);
const FORWARDED: [libc::c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];

extern "C" fn on_signal(sig: libc::c_int) {
    if (0..32).contains(&sig) {
        RECEIVED.fetch_or(1 << sig, Ordering::SeqCst);
    }
}

fn take_signals(flags: &AtomicU32) -> Vec<libc::c_int> {
    let bits = flags.swap(0, Ordering::SeqCst);
    FORWARDED
        .iter()
        .copied()
        .filter(|s| bits & (1 << s) != 0)
        .collect()
}

/// Catch INT, TERM and HUP for the life of the value, to forward them to the tree.
struct Forwarding(Vec<(libc::c_int, libc::sigaction)>);

impl Forwarding {
    fn install() -> Forwarding {
        let mut old = Vec::new();
        for sig in FORWARDED {
            // SAFETY: a zeroed sigaction is valid; the handler only touches an atomic.
            unsafe {
                let mut act: libc::sigaction = std::mem::zeroed();
                act.sa_sigaction = on_signal as *const () as libc::sighandler_t;
                libc::sigemptyset(&mut act.sa_mask);
                let mut prev: libc::sigaction = std::mem::zeroed();
                if libc::sigaction(sig, &act, &mut prev) == 0 {
                    old.push((sig, prev));
                }
            }
        }
        Forwarding(old)
    }
}

impl Drop for Forwarding {
    fn drop(&mut self) {
        for (sig, prev) in &self.0 {
            // SAFETY: restoring the action saved by `install`.
            unsafe {
                libc::sigaction(*sig, prev, std::ptr::null_mut());
            }
        }
    }
}

/// Run `argv` under `spec` with the detected method, inheriting stdio; print the
/// fallback warning, any reached limit and (with `MEMCAP_PEAK` set) the peak on
/// stderr; return the exit status. This is `hgl-ai cap`.
pub fn run(spec: &CapSpec, argv: &[OsString]) -> io::Result<i32> {
    run_with(spec, Method::detect(), argv)
}

/// [`run`] with an explicit method.
pub fn run_with(spec: &CapSpec, method: Method, argv: &[OsString]) -> io::Result<i32> {
    run_in(spec, method, argv, None)
}

/// The share of the host an admitted cap has: its name, and an id no other cap has had
/// since boot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Admitted {
    pub share: String,
    pub id: String,
}

/// [`run`] for a cap the host has admitted. The caps inside it take no share of their own,
/// so their sum must stay within its size: they join a slice of this cap that has its
/// limit. Without a slice the [`Method::Rlimit`] watchdog counts the whole tree.
pub fn run_admitted(spec: &CapSpec, argv: &[OsString], share: &Admitted) -> io::Result<i32> {
    run_in(spec, Method::detect(), argv, Some(share))
}

fn run_in(
    spec: &CapSpec,
    method: Method,
    argv: &[OsString],
    share: Option<&Admitted>,
) -> io::Result<i32> {
    // Steps inherit this limit: parallel test and build steps exhaust a low soft
    // RLIMIT_NOFILE even when the host allows far more (hgl-ai#1157, hgl-ai#1146).
    if let Err(e) = nofile::raise() {
        eprintln!(
            "{PREFIX}: cannot raise the soft file-descriptor limit ({e}); steps keep the current limit"
        );
    }
    let Some((program, args)) = argv.split_first() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "no command to run",
        ));
    };
    let mut cap_slice = None;
    if let (Method::Scope, Some(s)) = (method, share) {
        let Some(name) = make_cap_slice(&s.id, spec) else {
            eprintln!("{PREFIX}: could not make a slice for this cap; retrying without it");
            return run_in(spec, Method::Rlimit, argv, share);
        };
        cap_slice = Some(name);
    }
    if let Some(w) = method.warning(spec) {
        eprintln!("{w}");
    }
    let mut base = Command::new(program);
    base.args(args);
    if let Some(s) = share {
        let sliced = if cap_slice.is_some() { SLICED } else { "" };
        base.env(SHARE_ENV, format!("{}{sliced}", s.share));
    }
    RECEIVED.store(0, Ordering::SeqCst);
    let forwarding = Forwarding::install();
    let mut command = CapCommand::new(*spec, &base).method(method);
    command.cap_slice.clone_from(&cap_slice);
    let child = match command.spawn() {
        Ok(c) => c,
        Err(e) => {
            if let Some(name) = &cap_slice {
                release_cap_slice(name);
            }
            let (msg, code) = match e.kind() {
                io::ErrorKind::NotFound => ("command not found".to_string(), 127),
                io::ErrorKind::PermissionDenied => ("permission denied".to_string(), 126),
                _ => (e.to_string(), 126),
            };
            eprintln!("{PREFIX}: {}: {msg}", program.to_string_lossy());
            return Ok(code);
        }
    };
    let outcome = child.wait_with_signals(Some(&RECEIVED))?;
    // A signal may have arrived after the supervisor's last check; any signal
    // received means the user ended the run.
    let interrupted = outcome.forwarded || RECEIVED.load(Ordering::SeqCst) != 0;
    drop(forwarding);
    // Retry without the scope only when the scope itself failed: a run that was
    // interrupted, stopped or reached a limit must not rerun the command (hgl-ai#1140).
    if !outcome.started
        && method == Method::Scope
        && !interrupted
        && !outcome.stopped
        && !outcome.limit_reached()
    {
        eprintln!("{PREFIX}: systemd-run did not start a scope; retrying without it");
        return run_in(spec, Method::Rlimit, argv, share);
    }
    for line in outcome.report(spec) {
        eprintln!("{line}");
    }
    if std::env::var_os("MEMCAP_PEAK").is_some_and(|v| !v.is_empty() && v != "0")
        && let Some(line) = outcome.peak_line(spec)
    {
        eprintln!("{line}");
    }
    Ok(outcome.status)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn only_a_cgroup_known_to_be_empty_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let events = dir.path().join("cgroup.events");
        let empty = || empties(dir.path(), Duration::ZERO);
        // Gone with its cgroup.
        assert!(empty());
        std::fs::write(&events, "populated 0\nfrozen 0\n").unwrap();
        assert!(empty());
        std::fs::write(&events, "populated 1\nfrozen 0\n").unwrap();
        assert!(!empty());
        std::fs::write(&events, "").unwrap();
        assert!(!empty());
        // It opens and cannot be read.
        std::fs::remove_file(&events).unwrap();
        std::fs::create_dir(&events).unwrap();
        assert!(!empty());
    }

    #[test]
    fn term_grace_starts_after_signal_delivery() {
        let start = Instant::now();
        let clock = std::cell::Cell::new(start);
        let grace = Duration::from_secs(1);
        let phase = term_phase(|| clock.set(start + grace), || clock.get());
        let Phase::Term(since) = phase else {
            panic!("expected TERM phase");
        };
        // A delayed signal operation must not consume any of the grace period.
        assert!(clock.get().duration_since(since) < grace);
        assert_eq!(since, start + grace);
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_size("16G"), Ok(16 << 30));
        assert_eq!(parse_size("512M"), Ok(512 << 20));
        assert_eq!(parse_size("100m"), Ok(100 << 20));
        assert_eq!(parse_size("64GiB"), Ok(64 << 30));
        assert_eq!(parse_size("2GB"), Ok(2 << 30));
        assert_eq!(parse_size("1.5G"), Ok(3 << 29));
        assert_eq!(parse_size("4096B"), Ok(4096));
        assert_eq!(parse_size(" 1T "), Ok(1 << 40));
        for bad in [
            "",
            "16",
            "G",
            "0M",
            "1.2.3G",
            "16X",
            "-1G",
            "99999999999P",
            ".G",
            "1GG",
        ] {
            assert!(parse_size(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn formatting() {
        assert_eq!(format_size(16 << 30), "16G");
        assert_eq!(format_size(512 << 20), "512M");
        assert_eq!(format_size(3 << 29), "1.5G");
        assert_eq!(format_size(1000), "1000");
        assert_eq!(format_size((100 << 20) + 1), "101M");
        assert_eq!(format_duration(Duration::from_secs(240)), "4m");
        assert_eq!(format_duration(Duration::from_secs(7200)), "2h");
        assert_eq!(format_duration(Duration::from_secs(45)), "45s");
        assert_eq!(format_duration(Duration::from_millis(1500)), "1.5s");
    }

    #[test]
    fn report_parsing() {
        let text = "started\nrc 137\nlow 0\nhigh 0\nmax 41\noom 1\noom_kill 1\noom_group_kill 0\npeak 104857600\n";
        assert_eq!(
            parse_report(text),
            Report {
                oom: true,
                local_oom: false,
                local_kills_reported: false,
                started: true,
                oom_kills: 1,
                group_kills: 0,
                peak: Some(100 << 20)
            }
        );
        assert_eq!(
            parse_report("started\nrc 0\npeak \n"),
            Report {
                oom: false,
                local_oom: false,
                local_kills_reported: false,
                started: true,
                oom_kills: 0,
                group_kills: 0,
                peak: None
            }
        );
        assert_eq!(parse_report(""), Report::default());
        let text = "started\nrc 137\noom_kill 0\noom_group_kill 0\nlocal oom_kill 2\nlocal oom_group_kill 1\npeak 5\n";
        assert_eq!(
            parse_report(text),
            Report {
                oom: false,
                local_oom: false,
                local_kills_reported: false,
                started: true,
                oom_kills: 2,
                group_kills: 1,
                peak: Some(5)
            }
        );
    }

    #[test]
    fn nested_oom_cannot_mask_a_later_host_kill_of_the_reporter() {
        let slice = parse_report("oom 1\noom_kill 2\nlocal oom 0\nlocal oom_kill 0");
        for text in ["", "started\n", "started\nrc 137\nlocal oom_kill "] {
            let report = scope_report(text);
            let classify = |status| {
                CapOutcome {
                    started: report.started,
                    scope_kills_reported: report.local_kills_reported,
                    ..outcome(status)
                }
                .classify_memory(&slice, None, 100 << 20)
            };
            assert_eq!(classify(137), StepMemory::HostOom);
            assert_eq!(classify(1), StepMemory::HostOom);
            assert_eq!(classify(0), StepMemory::Within);
        }
    }

    #[test]
    fn step_kills_need_local_pressure_to_be_cap_failures() {
        let cap = 100 << 20;
        let mut run = outcome(137);
        let victim = parse_report("oom 0\noom_kill 1");
        let low = Some(cap / 2);
        assert_eq!(run.classify_memory(&victim, low, cap), StepMemory::HostOom);
        assert_eq!(
            run.classify_memory(&victim, Some(cap), cap),
            StepMemory::HostOom
        );
        assert_eq!(
            run.classify_memory(&parse_report("oom 1\noom_kill 1\nlocal oom 1"), low, cap),
            StepMemory::Limit
        );
        assert_eq!(
            run.classify_memory(&Report::default(), low, cap),
            StepMemory::Within
        );
        let events = "oom 1\noom_kill 1\nlocal oom 0\nlocal oom_kill 0";
        let nested = parse_report(events);
        let complete = scope_report(events);
        assert!(!scope_memory_limit(&complete, &outcome(0), cap));
        run.scope_kills_reported = complete.local_kills_reported;
        assert_eq!(
            outcome(0).classify_memory(&nested, Some(cap), cap),
            StepMemory::Within
        );
        assert_eq!(
            run.classify_memory(&nested, Some(cap), cap),
            StepMemory::Within
        );
        run.oom_kills = 1;
        run.memory_limit = true;
        assert_eq!(
            run.classify_memory(&Report::default(), low, cap),
            StepMemory::HostOom
        );
        assert_eq!(
            run.classify_memory(&Report::default(), Some(cap), cap),
            StepMemory::HostOom
        );
        run.local_oom = true;
        assert_eq!(
            run.classify_memory(&Report::default(), low, cap),
            StepMemory::Limit
        );
    }

    #[test]
    fn a_kill_at_the_peak_is_the_memory_limit() {
        let limit = 100 << 20;
        // The runner's case: KILL at exactly the limit, no `oom_kill` counted yet.
        let at = Report {
            started: true,
            peak: Some(limit),
            ..Report::default()
        };
        assert!(scope_memory_limit(&at, &outcome(137), limit));
        let near = Report {
            peak: Some(limit - (1 << 20)),
            ..at
        };
        assert!(scope_memory_limit(&near, &outcome(137), limit));
        let low = Report {
            peak: Some(limit / 2),
            ..Report::default()
        };
        assert!(!scope_memory_limit(&low, &outcome(137), limit));
        assert!(!scope_memory_limit(&at, &outcome(0), limit));
        assert!(!scope_memory_limit(&at, &outcome(143), limit));
        let timed = CapOutcome {
            time_limit: true,
            ..outcome(137)
        };
        assert!(
            !scope_memory_limit(&at, &timed, limit),
            "the cap's own KILL"
        );
        let no_peak = Report {
            peak: None,
            ..Report::default()
        };
        assert!(!scope_memory_limit(&no_peak, &outcome(137), limit));
        let group = Report {
            group_kills: 1,
            ..Report::default()
        };
        assert!(scope_memory_limit(&group, &outcome(0), limit));
        assert_eq!(peak_slack(100 << 20), 2 << 20);
        assert_eq!(peak_slack(64 << 30), 64 << 20);
    }

    fn outcome(command_status: i32) -> CapOutcome {
        CapOutcome {
            status: command_status,
            command_status,
            method: Method::Scope,
            memory_limit: false,
            time_limit: false,
            stopped: false,
            killed: false,
            oom_kills: 0,
            local_oom: false,
            scope_kills_reported: false,
            peak_bytes: None,
            started: true,
            forwarded: false,
        }
    }

    #[test]
    fn a_reached_limit_never_passes_for_a_finished_run() {
        assert_eq!(final_status(&outcome(7)), 7);
        let mem = CapOutcome {
            memory_limit: true,
            ..outcome(0)
        };
        assert_eq!(final_status(&mem), STATUS_KILL);
        let mem = CapOutcome {
            memory_limit: true,
            ..outcome(143)
        };
        assert_eq!(final_status(&mem), STATUS_TERM);
        let time = CapOutcome {
            time_limit: true,
            ..outcome(0)
        };
        assert_eq!(final_status(&time), STATUS_TERM);
        let time = CapOutcome {
            time_limit: true,
            killed: true,
            ..outcome(1)
        };
        assert_eq!(final_status(&time), STATUS_KILL);
    }

    #[test]
    fn report_lines() {
        let spec = CapSpec::new(100 << 20).with_time(Duration::from_secs(240));
        assert!(outcome(0).report(&spec).is_empty());
        let mem = CapOutcome {
            memory_limit: true,
            oom_kills: 2,
            status: 137,
            ..outcome(137)
        };
        assert_eq!(
            mem.report(&spec),
            [
                "hgl-ai cap: the 100M memory limit was reached; the kernel killed 2 process(es) of this command (exit status 137)"
            ]
        );
        let at_peak = CapOutcome {
            memory_limit: true,
            peak_bytes: Some(100 << 20),
            status: 137,
            ..outcome(137)
        };
        assert_eq!(
            at_peak.report(&spec),
            [
                "hgl-ai cap: the 100M memory limit was reached; the kernel killed this command at a peak of 100M (exit status 137)"
            ]
        );
        let time = CapOutcome {
            time_limit: true,
            killed: true,
            status: 137,
            ..outcome(137)
        };
        assert_eq!(
            time.report(&spec),
            [
                "hgl-ai cap: the 4m time limit was reached; the command did not stop within 10s of TERM and was killed (exit status 137)"
            ]
        );
        let peak = CapOutcome {
            peak_bytes: Some(3 << 29),
            method: Method::Rlimit,
            ..outcome(0)
        };
        assert_eq!(
            peak.peak_line(&CapSpec::new(16 << 30)).unwrap(),
            "hgl-ai cap: peak 1.5G of 16G (sampled)"
        );
        assert!(
            Method::Rlimit
                .warning(&spec)
                .unwrap()
                .contains("per-process address-space limit of 100M")
        );
        assert_eq!(Method::Scope.warning(&spec), None);
    }

    #[test]
    fn turn_slices() {
        assert_eq!(
            turn_slice("build-1-W1-4242-7"),
            "app-hgl_ai_turn_build_1_w1_4242_7.slice"
        );
        assert!(valid_slice(&turn_slice(&"x".repeat(300))));
        for bad in [
            "",
            ".slice",
            "a.scope",
            "-a.slice",
            "a b.slice",
            "a/b.slice",
        ] {
            assert!(!valid_slice(bad), "{bad:?}");
        }
        let set = |v: Option<&str>| vec![(OsString::from(SLICE_ENV), v.map(OsString::from))];
        assert_eq!(
            inherited_slice(&set(Some("app-x.slice"))).as_deref(),
            Some("app-x.slice")
        );
        assert_eq!(inherited_slice(&set(Some("bad name"))), None);
        assert_eq!(inherited_slice(&set(None)), None, "removed by the command");
        let d = tempfile::tempdir().unwrap();
        let tmp = vec![(OsString::from("TMPDIR"), Some(d.path().as_os_str().into()))];
        assert_eq!(report_dir(&tmp), d.path());
        let gone = vec![(OsString::from("TMPDIR"), Some("/nonexistent/x".into()))];
        assert_eq!(report_dir(&gone), std::env::temp_dir());
    }

    #[test]
    fn tree_walk() {
        let t = HashMap::from([
            (1, (0, 10)),
            (2, (1, 20)),
            (3, (2, 30)),
            (4, (1, 40)),
            (5, (9, 50)),
        ]);
        let mut d = descendants_in(&t, 2);
        d.sort();
        assert_eq!(d, [2, 3]);
        let mut d = descendants_in(&t, 1);
        d.sort();
        assert_eq!(d, [1, 2, 3, 4]);
    }

    #[test]
    fn this_process_is_measured() {
        let (members, rss) = tree_rss(std::process::id());
        assert!(members.contains(&std::process::id()));
        assert!(rss > 0);
        let me = std::process::id();
        let ppid = std::os::unix::process::parent_id();
        assert_eq!(process_table().get(&me).map(|e| e.0), Some(ppid));
    }
}
