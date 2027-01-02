pub mod container;
mod cpu;
mod draining;
pub mod dry_run;
pub mod health;
pub mod host;
mod lines;
pub use lines::{SoftLimits, not_admitted_line, waiting_line};
pub mod nofile;
pub mod procs;
#[cfg(target_os = "macos")]
mod run_groups;
pub mod sandbox;
pub mod seatbelt;
mod settings;
#[cfg(target_os = "linux")]
pub mod slice_record;

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use hgl_ai_kit::clock::host_monotonic;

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
/// How long the scope's reporter may outlive the KILL of its command, to write its report.
const REPORT_GRACE: Duration = Duration::from_secs(2);
const REPORT_ENV: &str = "HGL_AI_CAP_REPORT";
/// Names the turn slice a nested cap puts its scope in ([`CapCommand::slice`]).
pub const SLICE_ENV: &str = "HGL_AI_SLICE";
/// Names the share of the host an admitted cap runs under, for the caps inside it
/// ([`run_admitted`]).
pub const SHARE_ENV: &str = "HGL_AI_CAP_SHARE";
/// Set by v2's builder for a step that its pool admitted, whose caps ask for no share.
pub const POOLED_ENV: &str = "HGL_AI_STEP_POOLED";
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

pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["K", "M", "G", "T", "P"];
    let mut unit = None;
    let mut value = bytes as f64;
    for u in UNITS {
        if value < 1024.0 {
            break;
        }
        value /= 1024.0;
        unit = Some(u);
    }
    let Some(u) = unit else {
        return bytes.to_string();
    };
    if value.fract() == 0.0 {
        format!("{value:.0}{u}")
    } else if value < 10.0 {
        format!("{:.1}{u}", (value * 10.0).ceil() / 10.0)
    } else {
        format!("{:.0}{u}", value.ceil())
    }
}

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
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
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

pub(crate) fn runtime_dir() -> PathBuf {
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
        // Inside cap's own sandbox no Unix socket can be made: go straight to the other method.
        if std::os::unix::net::UnixDatagram::unbound().is_err() {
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
    child.is_ok_and(|mut child| succeeds(&mut child, after(wait)))
}

/// What a helper has written, less than a pipe holds, when it succeeds before `expired`.
fn output_before(cmd: &mut Command, expired: impl FnMut() -> bool) -> Option<String> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    if !succeeds(&mut child, expired) {
        return None;
    }
    written(child.stdout.take()?)
}

/// What is in `pipe` now, up to [`SMALL_READ`]. It does not wait for the end, which does not
/// come while a process that the writer left holds the pipe.
fn written(pipe: impl io::Read + std::os::fd::AsRawFd) -> Option<String> {
    use std::io::Read as _;
    let fd = pipe.as_raw_fd();
    // SAFETY: `fd` is open, as `pipe` owns it; this changes only how it is read.
    let set = unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        flags >= 0 && libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) == 0
    };
    if !set {
        return None;
    }
    let mut out = Vec::new();
    match pipe.take(SMALL_READ).read_to_end(&mut out) {
        Err(e) if e.kind() != io::ErrorKind::WouldBlock => None,
        _ => Some(String::from_utf8_lossy(&out).into_owned()),
    }
}

/// Whether `wait` from now is over.
fn after(wait: Duration) -> impl FnMut() -> bool {
    let deadline = Instant::now() + wait;
    move || Instant::now() >= deadline
}

/// Whether a helper ends with success before `expired`. One that still runs then is killed.
fn succeeds(child: &mut std::process::Child, mut expired: impl FnMut() -> bool) -> bool {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if !expired() => std::thread::sleep(POLL),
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

/// Give the slice `name` the turn's limit (a runtime drop-in; the slice is loaded on
/// first use). Whether it worked.
fn make_slice(name: &str, spec: &CapSpec) -> bool {
    systemctl(&[
        "set-property",
        "--runtime",
        name,
        &format!("MemoryMax={}", spec.mem_bytes),
        "MemorySwapMax=0",
    ])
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
/// That of an author run is in the slice `common` ([`cpu`]), with a weight of its own, so
/// that the runs in there share evenly.
fn make_cap_slice(id: &str, spec: &CapSpec, common: Option<&str>) -> Option<String> {
    let mut limits = vec![
        ("MemoryMax", spec.mem_bytes.to_string()),
        ("MemorySwapMax", "0".to_owned()),
    ];
    let parent = match common {
        Some(common) => {
            limits.push(("CPUWeight", "100".to_owned()));
            common.to_owned()
        }
        None => container::parent_slice(),
    };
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
                .arg(limits.len().to_string())
                .args(limits.iter().flat_map(|(k, v)| [*k, "t", v.as_str()]))
                .arg("0")
                .env("XDG_RUNTIME_DIR", runtime_dir()),
            SYSTEMCTL_WAIT,
        );
    made.then_some(name)
}

/// The cgroup of slice `name`; `Some(None)` when it has none, `None` when that is not known.
fn slice_group(name: &str) -> Option<Option<PathBuf>> {
    let group = output_before(
        Command::new("systemctl")
            .args(["--user", "show", "--property=ControlGroup", "--value", name])
            .env("XDG_RUNTIME_DIR", runtime_dir()),
        after(SYSTEMCTL_WAIT),
    )?;
    let group = group.trim();
    Some((!group.is_empty()).then(|| PathBuf::from(format!("/sys/fs/cgroup{group}"))))
}

/// Stop the slice of a cap that ended, once it is known to be empty. `group` is its
/// [`slice_group`]. A process that outlived the KILL keeps the slice and its limit.
fn release_cap_slice(name: &str, group: Option<Option<PathBuf>>, wait: Duration) {
    let Some(group) = group else { return };
    // A slice without a cgroup holds nothing.
    if group.is_none_or(|dir| empties(&dir, wait)) {
        systemctl(&["stop", name]);
    } else {
        eprintln!(
            "{PREFIX}: processes of the command may still run after {} (cap.slice_wait); its slice and limit stay with them",
            format_duration(wait)
        );
    }
}

/// The `cgroup.events` of a cgroup; `None` when there is no such cgroup.
fn group_events(dir: &Path) -> io::Result<Option<std::fs::File>> {
    match std::fs::File::open(dir.join("cgroup.events")) {
        Ok(events) => Ok(Some(events)),
        Err(e) if group_gone(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

fn group_gone(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENODEV))
}

/// Whether a process is in the cgroup of these [`group_events`] or in one under it.
fn populated(mut events: &std::fs::File) -> io::Result<bool> {
    use std::io::{Read as _, Seek as _};
    let mut text = String::new();
    match events
        .rewind()
        .and_then(|()| events.read_to_string(&mut text))
    {
        Ok(_) if text.lines().any(|l| l == "populated 0") => Ok(false),
        Ok(_) if text.lines().any(|l| l == "populated 1") => Ok(true),
        Ok(_) => Err(io::Error::other("cgroup.events has no populated line")),
        Err(e) if group_gone(&e) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Whether it is certain that no process is left in a cgroup and those under it, now or
/// within `wait`: the kernel signals a change of `cgroup.events` as priority data.
fn empties(dir: &Path, wait: Duration) -> bool {
    use std::os::fd::AsRawFd as _;
    let events = match group_events(dir) {
        Ok(Some(events)) => events,
        Ok(None) => return true,
        Err(_) => return false,
    };
    let empty = || populated(&events).is_ok_and(|p| !p);
    if empty() {
        return true;
    }
    let mut fd = libc::pollfd {
        fd: events.as_raw_fd(),
        events: libc::POLLPRI,
        revents: 0,
    };
    let wait = wait.as_millis().try_into().unwrap_or(libc::c_int::MAX);
    // SAFETY: `fd` is one valid pollfd of an open file.
    unsafe { libc::poll(&mut fd, 1, wait) };
    empty()
}

/// TERM every process left in the cgroup, KILL them after `grace`, and wait a moment for
/// them to go.
fn drain(cg: &Path, grace: Duration) {
    if !signal_group(cg, libc::SIGTERM) {
        return;
    }
    let end = Instant::now() + grace;
    while Instant::now() < end && !cgroup_procs(cg).is_empty() {
        std::thread::sleep(POLL);
    }
    kill_group(cg, REPORT_GRACE);
}

/// Signal every process in the cgroup and those under it. Whether there was one.
fn signal_group(cg: &Path, sig: libc::c_int) -> bool {
    let pids = cgroup_procs(cg);
    for &p in &pids {
        send(p, sig);
    }
    !pids.is_empty()
}

/// KILL what is in the cgroup, and what it still starts, until none is left or `wait` is
/// over.
fn kill_group(cg: &Path, wait: Duration) {
    let start = Instant::now();
    while signal_group(cg, libc::SIGKILL) {
        std::thread::sleep(POLL.min(wait.saturating_sub(start.elapsed())));
        if start.elapsed() >= wait {
            break;
        }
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

/// Private entry point of the reporter that systemd-run execs in the scope.
#[doc(hidden)]
pub const INNER: &str = "cap-scope-reporter";
/// [`INNER`] for a [`CapCommand::tied`] run ([`recorded_scope_reporter`]).
#[doc(hidden)]
pub const INNER_RECORDED: &str = "cap-recorded-scope-reporter";

static REPORTER: OnceLock<PathBuf> = OnceLock::new();

/// Select the cap executable for this process's Linux scopes before starting
/// commands. Repeating the same selection is harmless. Otherwise the library
/// resolves HGL_AI_CAP or the installed `cap` on the caller's PATH, independently
/// of the command's environment and working directory.
pub fn set_scope_reporter(path: impl AsRef<Path>) -> io::Result<()> {
    let path = std::path::absolute(path)?;
    if REPORTER.get_or_init(|| path.clone()) != &path {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "a different scope reporter is already configured",
        ));
    }
    Ok(())
}

fn reporter_exe() -> io::Result<PathBuf> {
    if let Some(path) = REPORTER.get() {
        return Ok(path.clone());
    }
    let program = std::env::var_os("HGL_AI_CAP").unwrap_or_else(|| "cap".into());
    sandbox::executable(&program)
}

/// Stay in the foreground with the command, then sample its cgroup before
/// it disappears. Keep the report open across the wait even if unlinked.
#[doc(hidden)]
pub fn scope_reporter(command: &[OsString]) -> i32 {
    report_scope(command, None)
}

fn report_scope(command: &[OsString], begun: Option<libc::c_int>) -> i32 {
    use std::io::Write;
    let Some((program, args)) = command.split_first() else {
        return 125;
    };
    // In the scope now, which tells that it runs: it may outlive cap ([`CapCommand::tied`]).
    #[cfg(target_os = "linux")]
    // SAFETY: changes only which signal the parent's death sends to this process.
    unsafe {
        libc::prctl(libc::PR_SET_PDEATHSIG, 0, 0, 0, 0);
    }
    let Some(path) = std::env::var_os(REPORT_ENV) else {
        return 125;
    };
    let Ok(mut file) = std::fs::OpenOptions::new().append(true).open(path) else {
        return 125;
    };
    let _handlers = Forwarding::install();
    if file.write_all(b"started\n").is_err() {
        return 125;
    }
    if let Some(pipe) = begun
        && say_started(pipe).is_err()
    {
        return 125;
    }
    let status = match Command::new(program)
        .args(args)
        .env_remove(REPORT_ENV)
        .status()
    {
        Ok(status) => status,
        Err(e) => {
            let (code, msg) = exec_error(&e);
            eprintln!(
                "{PREFIX}: {}: {msg}",
                program.to_string_lossy().escape_debug()
            );
            return code;
        }
    };
    let code = status_code(status);
    let _ = writeln!(file, "rc {code}");
    if let Some(group) = cgroup_of("self") {
        let cg = PathBuf::from(format!("/sys/fs/cgroup{group}"));
        for (name, prefix) in [("memory.events", ""), ("memory.events.local", "local ")] {
            if let Ok(events) = read_limited(cg.join(name), SMALL_READ) {
                for line in events.lines() {
                    let _ = writeln!(file, "{prefix}{line}");
                }
            }
        }
        if let Ok(peak) = read_limited(cg.join("memory.peak"), SMALL_READ) {
            let _ = writeln!(file, "peak {}", peak.trim());
        }
    }
    // Preserve the distinction in the supervisor's wait result, independently
    // of the writable report. An ordinary exit 137 must stay an ordinary exit.
    if status.signal() == Some(libc::SIGKILL) {
        // SAFETY: raise targets only this reporter, after its writes completed.
        unsafe { libc::raise(libc::SIGKILL) };
    }
    code
}

/// [`scope_reporter`] of a [`CapCommand::tied`] run: the first argument is the number of the
/// inherited pipe on which it says that it starts the command that follows.
#[doc(hidden)]
pub fn recorded_scope_reporter(args: &[OsString]) -> i32 {
    match args.split_first() {
        Some((pipe, command)) => match pipe.to_str().and_then(|n| n.parse().ok()) {
            Some(pipe) => report_scope(command, Some(pipe)),
            None => 125,
        },
        None => 125,
    }
}

/// Say on the inherited `pipe` that the command starts, and keep the pipe from it, so that
/// it cannot change what was said. The number is not taken over: this opens the pipe anew,
/// by this process's own `/proc`, which needs no access to cap's.
fn say_started(pipe: libc::c_int) -> io::Result<()> {
    use std::io::Write as _;
    std::fs::OpenOptions::new()
        .write(true)
        .open(format!("/proc/self/fd/{pipe}"))?
        .write_all(b"started")?;
    // SAFETY: changes only whether the descriptor stays open across an exec.
    if unsafe { libc::fcntl(pipe, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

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
    /// The slice of an admitted cap ([`run_command`]), and [`Admitted::slice_wait`].
    cap_slice: Option<(String, Duration)>,
    /// The kernel kills `systemd-run` if this process dies before the reporter is in the
    /// scope: a slice in a [`slice_record`] that is empty after cap's death stays empty.
    /// The reporter says on a pipe that it starts the command ([`CapChild::begun`]).
    #[cfg(target_os = "linux")]
    tied: bool,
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
            cap_slice: None,
            #[cfg(target_os = "linux")]
            tied: false,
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
        self.spawn_confined(None)
    }

    fn spawn_confined(self, _sandbox: Option<&sandbox::Launch>) -> io::Result<CapChild> {
        let mut report = None;
        // Only a recorded run has it, on Linux.
        #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
        let mut begun: Option<(io::PipeReader, io::PipeWriter)> = None;
        let mut own_slice = None;
        let (program, args) = (self.program, self.args);
        // The command enters its scope unconfined. This step then confines itself and
        // becomes the command, which so needs no way to the user's systemd (hgl-ai#3001).
        #[cfg(target_os = "linux")]
        let step = _sandbox.map(sandbox::Launch::step).transpose()?;
        #[cfg(target_os = "linux")]
        let (program, args) = match &step {
            Some(step) => step.wrap(program, args),
            None => (program, args),
        };
        let mut cmd = match self.method {
            Method::Scope => {
                let reporter = reporter_exe()?;
                let file = tempfile::Builder::new()
                    .prefix("hgl-ai-cap-")
                    .tempfile_in(report_dir(&self.envs))?;
                let join_slice = match &self.slice {
                    _ if self.cap_slice.is_some() => self.cap_slice.clone().map(|(s, _)| s),
                    // A recorded command's container: it runs there or not at all.
                    Some(s) if self.container_slice => {
                        if !valid_slice(s) {
                            return Err(io::Error::other(format!(
                                "{PREFIX}: not a slice name: {s}"
                            )));
                        }
                        Some(s.clone())
                    }
                    Some(s) if valid_slice(s) && make_slice(s, &self.spec) => {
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
                    ])
                    .arg(reporter);
                #[cfg(target_os = "linux")]
                if self.tied {
                    use std::os::fd::AsRawFd as _;
                    let (said, pipe) = io::pipe()?;
                    c.arg(INNER_RECORDED).arg(pipe.as_raw_fd().to_string());
                    begun = Some((said, pipe));
                }
                if begun.is_none() {
                    c.arg(INNER);
                }
                c.arg(&program)
                    .args(&args)
                    .env("XDG_RUNTIME_DIR", runtime_dir())
                    .env(REPORT_ENV, file.path());
                report = Some(file);
                c
            }
            Method::Rlimit => {
                let mut c = Command::new(&program);
                c.args(&args);
                let limit = self.spec.mem_bytes;
                if self.spec.address_limit {
                    // SAFETY: the closure only calls getrlimit/setrlimit, which are async-signal-safe.
                    unsafe {
                        c.pre_exec(move || limit_address_space(limit));
                    }
                }
                #[cfg(target_os = "macos")]
                if let Some(nice) = cpu::author_nice() {
                    // SAFETY: setpriority is a plain system call. A failure costs only the
                    // lower priority.
                    unsafe {
                        c.pre_exec(move || {
                            libc::setpriority(libc::PRIO_PROCESS, 0, nice);
                            Ok(())
                        });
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
        if let Some((s, _)) = &self.cap_slice {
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
            #[cfg(target_os = "macos")]
            let registration = run_groups::prepare(&mut cmd)?;
            // SAFETY: setsid and the prepared registration use only async-signal-safe
            // operations. The parent owns the registration lock until spawn returns.
            unsafe {
                cmd.pre_exec(move || {
                    let group = libc::setsid();
                    if group < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    #[cfg(target_os = "macos")]
                    if let Some(record) = &registration {
                        record.publish(group)?;
                    }
                    Ok(())
                });
            }
        } else if self.group {
            cmd.process_group(0);
        }
        #[cfg(target_os = "linux")]
        if let Some((_, pipe)) = &begun {
            use std::os::fd::AsRawFd as _;
            let pipe = pipe.as_raw_fd();
            let cap = std::process::id();
            // SAFETY: prctl, getppid and fcntl are async-signal-safe. `begun` keeps the
            // descriptor open until the child is spawned.
            unsafe {
                cmd.pre_exec(move || {
                    if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    // It may have died before the call.
                    if std::os::unix::process::parent_id() != cap {
                        return Err(io::Error::from_raw_os_error(libc::ESRCH));
                    }
                    if libc::fcntl(pipe, libc::F_SETFD, 0) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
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
        #[cfg(target_os = "linux")]
        if let Some(step) = &step {
            step.inherit(&mut cmd);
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
        #[cfg(target_os = "linux")]
        let session_leader = self
            .drain_session
            .then(|| hgl_ai_kit::session::Process::open(child.id()).ok())
            .flatten();
        let started = Instant::now();
        let hard_deadline = self.spec.time.map(|time| HardDeadline {
            elapsed: time,
            started,
            monotonic: host_monotonic().and_then(|start| start.checked_add(time)),
        });
        let pgid = self.group.then(|| child.id());
        Ok(CapChild {
            child,
            soft: SoftLimits::default(),
            subreaper: false,
            spec: self.spec,
            method: self.method,
            report,
            begun: begun.map(|(said, _)| said),
            started,
            hard_deadline,
            stop: Arc::new(AtomicBool::new(false)),
            slice: own_slice,
            cap_slice: self.cap_slice,
            author: None,
            pgid,
            session: self.drain_session,
            #[cfg(target_os = "linux")]
            session_leader,
            #[cfg(target_os = "linux")]
            refusal: step.map(|step| step.started()),
            #[cfg(target_os = "macos")]
            step_tree: None,
            #[cfg(target_os = "macos")]
            exit_limit: procs::macos::EXIT_LIMIT,
        })
    }
}

#[derive(Clone, Copy)]
struct HardDeadline {
    elapsed: Duration,
    started: Instant,
    monotonic: Option<Duration>,
}

impl HardDeadline {
    fn expired(self, now: Instant) -> bool {
        if let Some(deadline) = self.monotonic
            && let Some(current) = host_monotonic()
        {
            return current >= deadline;
        }
        now - self.started >= self.elapsed
    }

    fn as_millis(self) -> Option<u64> {
        self.monotonic?.as_millis().try_into().ok()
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
    let v = want.min(cur.rlim_max).min(cur.rlim_cur);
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
    soft: SoftLimits,
    subreaper: bool,
    spec: CapSpec,
    method: Method,
    report: Option<tempfile::NamedTempFile>,
    /// Holds a word once the reporter of a [`CapCommand::tied`] run starts the command.
    begun: Option<io::PipeReader>,
    started: Instant,
    hard_deadline: Option<HardDeadline>,
    stop: Arc<AtomicBool>,
    /// The turn slice this run made, stopped when it ends.
    slice: Option<String>,
    /// The slice of an admitted cap, and [`Admitted::slice_wait`].
    cap_slice: Option<(String, Duration)>,
    /// That slice is an author's: the common one follows the setting while this runs.
    author: Option<cpu::AuthorSlice>,
    pgid: Option<u32>,
    /// It leads a session that is a recorded command's container: what is left in it is
    /// signalled when it exits, before it is reaped.
    session: bool,
    #[cfg(target_os = "linux")]
    session_leader: Option<hgl_ai_kit::session::Process>,
    /// Says why a sandboxed command was not started.
    #[cfg(target_os = "linux")]
    refusal: Option<sandbox::Refusal>,
    #[cfg(target_os = "macos")]
    step_tree: Option<procs::macos::StepTree>,
    /// How long the counts after the leader's exit may stay incomplete.
    #[cfg(target_os = "macos")]
    exit_limit: Duration,
}

/// How a capped run ended.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CapOutcome {
    /// The status to report: the command's own, or 137/143 when a limit or a stop ended it.
    pub status: i32,
    /// The command's own status (128 + signal when a signal ended it).
    pub command_status: i32,
    /// The actual wait signal, before conversion to a shell status.
    #[serde(skip)]
    command_signal: Option<i32>,
    pub method: Method,
    pub memory_limit: bool,
    pub time_limit: bool,
    /// Ended by [`Stopper::stop`].
    pub stopped: bool,
    /// KILL was needed after TERM and the grace.
    pub killed: bool,
    /// Processes killed for memory: by the kernel (scope) or the watchdog (rlimit). In a
    /// scope it is 0 when the limit is known only from a SIGKILL at the peak. Kills without
    /// `memory_limit` are for an enclosing slice or the host.
    pub oom_kills: u64,
    /// The scope hit its own memory constraint (memory.events.local oom).
    pub local_oom: bool,
    /// The scope reporter returned its own victim count, including an explicit zero.
    pub scope_kills_reported: bool,
    /// Peak memory of the tree, when measured: the cgroup's `memory.peak`, or the
    /// watchdog's highest sample.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peak_bytes: Option<u64>,
    /// Peak held memory of the tree in bytes, excluding reclaimable page cache.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub held_peak_bytes: Option<u64>,
    /// `false` when `systemd-run` failed before the command started, or the scope could
    /// not record its start and so did not run it.
    pub started: bool,
    /// A TERM, INT or HUP received by [`run`] was forwarded to the command.
    pub forwarded: bool,
}

impl CapOutcome {
    fn from_wait(method: Method, status: ExitStatus) -> Self {
        let command_status = status_code(status);
        CapOutcome {
            status: command_status,
            command_status,
            command_signal: status.signal(),
            method,
            memory_limit: false,
            time_limit: false,
            stopped: false,
            killed: false,
            oom_kills: 0,
            local_oom: false,
            scope_kills_reported: false,
            peak_bytes: None,
            held_peak_bytes: None,
            started: true,
            forwarded: false,
        }
    }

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
            if self.command_signal == Some(libc::SIGKILL) && near {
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
        } else if self.method == Method::Scope && self.oom_kills > 0 {
            out.push(format!(
                "{PREFIX}: the kernel killed {} process(es) of this command, which had not reached its {size} memory limit: an enclosing slice or the host ran out of memory (exit status {})",
                self.oom_kills, self.status
            ));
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
    /// The caller owns the private session's exited leader and keeps it unreaped.
    fn drain_private_session(&mut self, grace: Duration) -> Option<io::Result<()>> {
        use hgl_ai_kit::session::Session;

        #[cfg(target_os = "linux")]
        {
            let leader = self.session_leader.take()?;
            let session = Session::pin(leader, REPORT_GRACE).ok()?;
            Some(session.cleanup(grace))
        }
        #[cfg(target_os = "macos")]
        {
            Some(Session::cleanup_unreaped(
                self.child.id(),
                grace,
                REPORT_GRACE,
            ))
        }
    }

    /// The launcher applied this marker to the command's inherited profile.
    #[cfg(target_os = "macos")]
    pub fn track_step(&mut self, tree: procs::macos::StepTree) {
        assert!(self.session && self.method == Method::Rlimit);
        self.step_tree = Some(tree);
    }

    /// Reap just this step, including the children it waited for. The
    /// daemon-wide RUSAGE_CHILDREN would count concurrently reaped peers.
    /// `figures` are for a running step and are read again at each incomplete census.
    /// On lost visibility, pause admission and keep supervising until empty.
    /// Retry retirement after reaping until the caller removes the record.
    #[cfg(target_os = "macos")]
    pub fn wait_profile(
        self,
        figures: impl FnMut() -> procs::macos::CensusFigures,
        mut pause: impl FnMut(&procs::macos::IncompleteCensus),
        retire: impl FnMut() -> bool,
    ) -> io::Result<(CapOutcome, Duration)> {
        let deadline = self.hard_deadline;
        self.supervise_profile(
            None,
            |now| deadline.is_some_and(|at| at.expired(now)),
            procs::macos::StepTree::sample,
            figures,
            Some(&mut pause),
            retire,
        )
    }

    #[cfg(target_os = "macos")]
    fn supervise_profile(
        self,
        signals: Option<&AtomicU32>,
        expired: impl FnMut(Instant) -> bool,
        sweep: impl FnMut(&procs::macos::StepTree, u32) -> procs::macos::Sample,
        figures: impl FnMut() -> procs::macos::CensusFigures,
        pause: Option<&mut dyn FnMut(&procs::macos::IncompleteCensus)>,
        retire: impl FnMut() -> bool,
    ) -> io::Result<(CapOutcome, Duration)> {
        self.supervise_profile_with(
            signals,
            expired,
            sweep,
            figures,
            pause,
            retire,
            None,
            host::DEFAULT_HELD_STEP,
        )
    }

    #[cfg(target_os = "macos")]
    #[allow(clippy::too_many_arguments)]
    fn supervise_profile_with(
        mut self,
        signals: Option<&AtomicU32>,
        mut expired: impl FnMut(Instant) -> bool,
        mut sweep: impl FnMut(&procs::macos::StepTree, u32) -> procs::macos::Sample,
        mut figures: impl FnMut() -> procs::macos::CensusFigures,
        mut pause: Option<&mut dyn FnMut(&procs::macos::IncompleteCensus)>,
        mut retire: impl FnMut() -> bool,
        mut share: Option<&mut host::Share>,
        held_step: u64,
    ) -> io::Result<(CapOutcome, Duration)> {
        let pid = self.id();
        // Keep the leader unreaped until the last complete census. The
        // same watchdog covers normal execution and cleanup of leftovers.
        let mut out = CapOutcome {
            status: 0,
            command_status: 0,
            command_signal: None,
            method: self.method,
            memory_limit: false,
            time_limit: false,
            stopped: false,
            killed: false,
            oom_kills: 0,
            local_oom: false,
            scope_kills_reported: false,
            peak_bytes: None,
            held_peak_bytes: None,
            started: true,
            forwarded: false,
        };
        let mut held = host::held::Held::for_share(held_step, share.as_deref());
        let mut term = None;
        // TERM goes to each process once: a repeat can interrupt its cleanup (hgl-ai#3005).
        let mut termed = procs::SentOnce::default();
        let mut profile_signals = procs::macos::ProfileSignals::default();
        let mut kill = procs::macos::KillGrace::default();
        let mut census = procs::macos::IncompleteCensus::default();
        let mut lost = None;
        let mut next = Instant::now();
        let mut reaped = None;
        let mut delay = false;
        let hard_at_ms = self.hard_deadline.and_then(HardDeadline::as_millis);
        let mut output = lines::Output::default();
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
            let pending = signals.map(take_signals).unwrap_or_default();
            if !exited
                && term.is_none()
                && !kill.started()
                && pending.is_empty()
                && now < next
                && !self.stop.load(Ordering::SeqCst)
                && !expired(now)
            {
                continue;
            }
            let mut sample = sweep(tree, pid);
            let needs_term = profile_signals.needs_term(&pending, exited);
            // Forward to the leader and the pinned profile members, including
            // detached workers. The original signal starts the grace period.
            for sig in pending {
                self.stop.store(true, Ordering::SeqCst);
                if !exited {
                    send(pid, sig);
                }
                sample.signal(sig);
                if sig == libc::SIGTERM {
                    // Each forwarded TERM is delivered, and counts as the sweep's.
                    sample.once(&mut termed, (!exited).then_some(pid), |_| true);
                }
                term.get_or_insert_with(Instant::now);
            }
            if !exited {
                sample.add_rss(procs::get(pid).map(|p| p.rss), procs::macos::Gap::LeaderRss);
            }
            if sample.rss > 0 {
                out.peak_bytes = out.peak_bytes.max(Some(sample.rss));
                if sample.complete() {
                    held.update(sample.rss, share.as_deref_mut());
                } else {
                    held.update_lower_bound(sample.rss, share.as_deref_mut());
                }
            } else if sample.complete() {
                held.update(0, share.as_deref_mut());
            }
            if !exited && term.is_none() && !self.stop.load(Ordering::SeqCst) {
                let elapsed = now - self.started;
                self.soft
                    .observe(elapsed, out.peak_bytes, hard_at_ms, &mut output);
            }
            let elapsed = self.started.elapsed();
            let overdue = kill.overdue(elapsed);
            let cleaning_up = lost.is_some();
            let stopping = exited || term.is_some();
            let figures = if sample.complete() || stopping {
                procs::macos::CensusFigures {
                    // Once the census is lost, eight counts repeat the pause again.
                    limit: (exited && !cleaning_up).then_some(self.exit_limit),
                    retries: 0,
                }
            } else {
                figures()
            };
            let gap = census.observe(&sample, overdue, !exited, stopping, elapsed, figures)?;
            // Retry a fork/exit race on the next poll, as often as the figures say.
            next = if census.repeat(figures) {
                now
            } else {
                now + SAMPLE
            };
            let now = Instant::now();
            // A cleanup delay cannot create a new timeout or erase a
            // limit already observed while the step was running.
            if !cleaning_up && !out.limit_reached() && !out.stopped {
                if self.stop.load(Ordering::SeqCst) {
                    out.stopped = true;
                } else if !exited && expired(now) {
                    out.time_limit = true;
                } else if sample.rss > self.spec.mem_bytes {
                    out.memory_limit = true;
                    out.oom_kills = sample.members.len() as u64 + u64::from(!exited);
                }
            }
            if let Some(gap) = gap {
                if let Some(pause) = &mut pause {
                    if lost.is_none() || gap.sweep_error().is_some() {
                        lost = Some(gap);
                    }
                    // Retry stale ledger publication even if the cause is unchanged
                    // and the outgoing builder no longer has a heartbeat.
                    pause(lost.as_ref().expect("observed census loss"));
                } else if !gap.limited() || !(out.limit_reached() || out.stopped) {
                    // `cap` itself has no reservation to retain: dropping the child
                    // stops its tree. Only a running command's limit or stop, found by
                    // the count that lost it, is the result instead; its cleanup then
                    // starts a strict count of its own.
                    return Err(io::Error::other(gap));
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
                if lost.is_some()
                    || sample.rss > self.spec.mem_bytes
                    || now.duration_since(since) >= self.spec.kill_after
                    || kill.started()
                {
                    kill.record(self.started.elapsed(), !exited, sample.members.len());
                    out.killed = out.stopped || out.time_limit;
                    if !exited {
                        send(pid, libc::SIGKILL);
                    }
                    sample.signal(libc::SIGKILL);
                } else if needs_term {
                    // The sweep still repeats, for a worker that starts during the grace.
                    sample.once(&mut termed, (!exited).then_some(pid), |p| match p {
                        Some(p) => p.signal(libc::SIGTERM).is_ok(),
                        None => {
                            send(pid, libc::SIGTERM);
                            true
                        }
                    });
                }
            }
        };
        output.finish();
        if let Some(gap) = lost
            && !out.limit_reached()
        {
            return Err(io::Error::other(gap));
        }
        out.held_peak_bytes = held.peak();
        out.forwarded = profile_signals.forwarded;
        let status = ExitStatus::from_raw(status);
        out.command_status = status_code(status);
        out.command_signal = status.signal();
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
        self.wait_with_share(signals, None, host::DEFAULT_HELD_STEP)
    }

    fn wait_with_share(
        self,
        signals: Option<&AtomicU32>,
        share: Option<&mut host::Share>,
        held_step: u64,
    ) -> io::Result<CapOutcome> {
        let deadline = self.hard_deadline;
        self.supervise_with(
            signals,
            |now| deadline.is_some_and(|at| at.expired(now)),
            share,
            held_step,
        )
    }

    /// Wait using the caller's hard deadline for the time limit. The TERM grace
    /// and process polling still use the monotonic system clock.
    pub fn wait_with_deadline(
        mut self,
        expired: impl FnMut(Instant) -> bool,
    ) -> io::Result<CapOutcome> {
        self.hard_deadline = None;
        self.supervise(None, expired)
    }

    /// Supply elapsed time for the time limit in a process test.
    #[cfg(feature = "integration")]
    #[doc(hidden)]
    pub fn wait_with_time_limit_clock(
        self,
        mut elapsed: impl FnMut(Instant) -> Duration,
    ) -> io::Result<CapOutcome> {
        let time = self.spec.time;
        self.wait_with_deadline(|now| time.is_some_and(|t| elapsed(now) >= t))
    }

    fn supervise(
        self,
        signals: Option<&AtomicU32>,
        expired: impl FnMut(Instant) -> bool,
    ) -> io::Result<CapOutcome> {
        self.supervise_with(signals, expired, None, host::DEFAULT_HELD_STEP)
    }

    fn supervise_with(
        mut self,
        signals: Option<&AtomicU32>,
        mut expired: impl FnMut(Instant) -> bool,
        mut share: Option<&mut host::Share>,
        held_step: u64,
    ) -> io::Result<CapOutcome> {
        #[cfg(target_os = "macos")]
        if self.step_tree.is_some() {
            let file = hgl_ai_kit::settings::default_path().ok();
            let mut census = settings::Census::new(file);
            return self
                .supervise_profile_with(
                    signals,
                    expired,
                    procs::macos::StepTree::sample,
                    || {
                        let (limit, retries) = census.read();
                        procs::macos::CensusFigures { limit, retries }
                    },
                    None,
                    || true,
                    share,
                    held_step,
                )
                .map(|(out, _)| out)
                .map_err(|e| match e.get_ref().and_then(|e| e.downcast_ref()) {
                    Some(gap @ procs::macos::IncompleteCensus { .. }) if gap.limited() => {
                        io::Error::other(format!("{e}; {}", census.text()))
                    }
                    _ => e,
                });
        }
        let me = self.child.id();
        let membership = |author: Option<&cpu::AuthorSlice>| Membership {
            subreaper: self.subreaper,
            helper: author.and_then(cpu::AuthorSlice::helper_pid),
        };
        let mut phase = Phase::Running;
        let mut time_limit = false;
        let mut stopped = false;
        let mut memory_limit = false;
        let mut forwarded = false;
        let mut watchdog_kills = 0u64;
        let mut peak: Option<u64> = None;
        let mut held = host::held::Held::for_share(held_step, share.as_deref());
        let mut next_sample = Instant::now();
        // The scope's cgroup, or the turn slice's that holds it and the tree's own caps.
        let mut scope_cg: Option<PathBuf> = None;
        let mut running = self.method == Method::Rlimit;
        // The failed process list that leaves open whether the tree is gone.
        let mut unproven: Option<io::Error> = None;
        let mut progress = lines::KillProgress::default();
        let hard_at_ms = self.hard_deadline.and_then(HardDeadline::as_millis);
        let mut output = lines::Output::default();
        let status = loop {
            if self.method == Method::Scope && scope_cg.is_none() {
                let slice = self
                    .slice
                    .as_ref()
                    .or(self.cap_slice.as_ref().map(|(s, _)| s));
                scope_cg = scope_cgroup(me).map(|cg| match slice {
                    Some(s) => slice_of(&cg, s).unwrap_or(cg),
                    None => cg,
                });
            }
            if self.session {
                // A session's leader is reaped only here, once it has exited and its
                // session is drained: unreaped, it holds its pid and so its session id,
                // and every process in the session is this command's (docs/build.md
                // BUILD-19, hgl-ai#778 r3 7180 F1).
                if exited_unreaped(me)? {
                    let remaining = match phase {
                        Phase::Running => self.spec.kill_after,
                        Phase::Term(since) => self.spec.kill_after.saturating_sub(since.elapsed()),
                        Phase::Kill(_) => Duration::ZERO,
                    };
                    #[cfg(target_os = "macos")]
                    let refused = !procs::readable();
                    #[cfg(not(target_os = "macos"))]
                    let refused = false;
                    let members = membership(self.author.as_ref());
                    // The shared drain covers a private session. A subreaper or scope
                    // can also own processes that left it. In the TERM phase the
                    // outcome also needs to know if cleanup escalated to KILL.
                    let shared = if !refused
                        && !matches!(phase, Phase::Term(_))
                        && !members.subreaper
                        && members.helper.is_none()
                        && scope_cg.is_none()
                    {
                        self.drain_private_session(remaining)
                    } else {
                        None
                    };
                    let drained = if let Some(result) = shared {
                        result.map(|()| false)
                    } else if refused {
                        drain_group(&mut self.child, remaining)
                    } else {
                        drain_session(me, remaining, members, scope_cg.as_deref())
                    };
                    if matches!(drained, Ok(true)) {
                        phase = Phase::Kill(Instant::now());
                    }
                    unproven = drained.err();
                    break self.child.wait()?;
                }
            } else if let Some(status) = self.child.try_wait()? {
                break status;
            }
            if let Some(author) = &mut self.author {
                author.recheck(self.started.elapsed(), scope_cg.as_deref());
            }
            #[cfg(target_os = "linux")]
            if self.subreaper {
                reap_adopted(me, self.author.as_mut())?;
            }
            let members = membership(self.author.as_ref());
            let now = Instant::now();
            let elapsed = now - self.started;
            let mut signal = |sig, spare| {
                unproven = progress.signal(
                    sig,
                    || signal_tree(me, scope_cg.as_deref(), sig, spare, self.pgid, members),
                    || self.started.elapsed(),
                );
            };
            if let Some(flags) = signals {
                for sig in take_signals(flags) {
                    forwarded = true;
                    signal(sig, None);
                    if matches!(phase, Phase::Running) {
                        stopped = true;
                        phase = Phase::Term(Instant::now());
                    }
                }
            }
            // A failed scope attempt has no command and must not emit a
            // warning that the fallback would repeat. Once seen, the start holds
            // even if the command empties the report.
            if !running {
                running = self
                    .report
                    .as_ref()
                    .is_some_and(|f| f.as_file().metadata().is_ok_and(|m| m.len() > 0));
            }
            if matches!(phase, Phase::Running) && running {
                self.soft.observe(elapsed, None, hard_at_ms, &mut output);
                #[cfg(target_os = "linux")]
                if self.method == Method::Scope
                    && now >= next_sample
                    && let Some(cg) = &scope_cg
                {
                    next_sample = now + SAMPLE;
                    if let Some(bytes) = host::held::cgroup_held(cg) {
                        held.update(bytes, share.as_deref_mut());
                    }
                    if self.soft.memory.is_some() {
                        peak = peak.max(scope_peak(cg));
                        self.soft.observe(elapsed, peak, hard_at_ms, &mut output);
                    }
                }
            }
            match phase {
                Phase::Running => {
                    let over_time = expired(now);
                    let stop = self.stop.load(Ordering::SeqCst);
                    if over_time || stop {
                        time_limit = over_time;
                        stopped = !over_time;
                        phase = term_phase(|| signal(libc::SIGTERM, None), Instant::now);
                    } else if self.method == Method::Rlimit && now >= next_sample {
                        // A failed list is a missed sample, not one of 0 bytes: it stays due
                        // and is taken at the next pass.
                        if let Ok((members, rss)) = tree_rss(me, members) {
                            next_sample = now + SAMPLE;
                            if rss > 0 {
                                peak = Some(peak.unwrap_or(0).max(rss));
                            }
                            held.update(rss, share.as_deref_mut());
                            self.soft.observe(elapsed, peak, hard_at_ms, &mut output);
                            if rss > self.spec.mem_bytes {
                                // Like the kernel at a cgroup limit: KILL, no grace. The Kill
                                // phase repeats it until the tree is gone.
                                memory_limit = true;
                                watchdog_kills = members.len() as u64;
                                phase = Phase::Kill(now);
                            }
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
                // The scope's reporter is spared for a moment so it can record the counters.
                let spare = (self.method == Method::Scope
                    && now.duration_since(since) < REPORT_GRACE)
                    .then_some(me);
                signal(libc::SIGKILL, spare);
                if self.method == Method::Rlimit
                    && let Some(line) = progress.report(me, self.started.elapsed())
                {
                    output.queue(line, false);
                }
            }
            std::thread::sleep(POLL);
        };
        let mut outcome = CapOutcome {
            memory_limit,
            time_limit,
            stopped,
            killed: matches!(phase, Phase::Kill(_)) && (time_limit || stopped),
            oom_kills: watchdog_kills,
            peak_bytes: peak,
            held_peak_bytes: held.peak(),
            forwarded,
            ..CapOutcome::from_wait(self.method, status)
        };
        let cap_group = self.cap_slice.as_ref().and_then(|(s, _)| slice_group(s));
        if let Some(file) = &self.report {
            let text = read_report(file.as_file(), SMALL_READ);
            let mut r = scope_report(text.as_deref().unwrap_or_default());
            if let Some(Some(cg)) = &cap_group {
                let read = |name| read_limited(cg.join(name), SMALL_READ).unwrap_or_default();
                let (events, local) = (read("memory.events"), read("memory.events.local"));
                r.own_slice(&events, &local, scope_peak(cg));
            }
            let ended_by_cap = time_limit || stopped || forwarded;
            outcome.started = match self.begun.take() {
                // Said or not, whatever became of the report. A pipe that cannot be read
                // proves nothing.
                Some(pipe) => written(pipe).is_none_or(|said| !said.is_empty()),
                None => {
                    running
                        || command_started(
                            text.as_deref().ok(),
                            file.as_file().metadata().is_ok_and(|m| m.nlink() > 0),
                            status.signal().is_some() && !ended_by_cap,
                        )
                }
            };
            outcome.peak_bytes = r.peak.or(peak);
            outcome.local_oom = r.local_oom;
            outcome.scope_kills_reported = r.local_kills_reported;
            // Counted for a kill that was not this cap's too: a caller tells a host or
            // slice that ran out from the kills without the limit.
            outcome.oom_kills = r.oom_kills.max(r.group_kills);
            outcome.memory_limit = scope_memory_limit(&r, &outcome, self.spec.mem_bytes);
        }
        if let (Some(_), Some(cg)) = (&self.slice, &scope_cg) {
            // The turn's peak counts the caps it ran too.
            let slice_peak = scope_peak(cg);
            outcome.peak_bytes = outcome.peak_bytes.max(slice_peak);
            // What is left in the slice goes as at a stop: TERM, the grace, KILL.
            drain(cg, self.spec.kill_after);
        }
        if let Some(s) = &self.slice {
            remove_slice(s);
        }
        if let Some((name, wait)) = &self.cap_slice {
            release_cap_slice(name, cap_group, *wait);
        }
        output.finish();
        // A final scope report can capture a memory spike between samples.
        // Cleanup time is not command time.
        if outcome.started {
            self.soft.observe_peak(outcome.peak_bytes);
        }
        if let Some(e) = unproven {
            return Err(io::Error::new(
                e.kind(),
                format!("cannot prove that the command's processes are gone: {e}"),
            ));
        }
        outcome.status = final_status(&outcome);
        Ok(outcome)
    }
}

fn scope_peak(cg: &Path) -> Option<u64> {
    ["memory.peak", "memory.current"]
        .into_iter()
        .find_map(|name| {
            read_limited(cg.join(name), SMALL_READ)
                .ok()?
                .trim()
                .parse()
                .ok()
        })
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

impl Report {
    /// Add what the slice of an admitted cap counted: its `memory.events`, the same of
    /// `.local`, and its peak. It has the cap's own limit, and it can reach that before the
    /// scope inside it does: the kernel then counts the limit in the slice, and the kill in
    /// the scope of the victim, which may be that of a cap inside. Only `memory.events` of
    /// the slice has every kill. While the slice itself never reached its limit, those are
    /// kills at a limit further in or out, and none of this cap's.
    fn own_slice(&mut self, events: &str, local_events: &str, peak: Option<u64>) {
        if parse_report(local_events).oom {
            let all = parse_report(events);
            self.local_oom = true;
            self.oom_kills = self.oom_kills.max(all.oom_kills);
            self.group_kills = self.group_kills.max(all.group_kills);
        }
        self.peak = self.peak.max(peak);
    }
}

/// Parse what the scope's reporter wrote: `started`, `rc N`, the cgroup's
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

/// The report through the supervisor's own handle, whatever became of its name.
fn read_report(file: &std::fs::File, limit: u64) -> io::Result<String> {
    use std::io::{Read, Seek};
    let mut file = file;
    let mut buf = Vec::new();
    file.rewind()?;
    file.take(limit).read_to_end(&mut buf)?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Whether the command may have run, so that it must never run again (hgl-ai#3000).
/// [`INNER`] runs it only after `started` is in the report. Only an empty report that is
/// still in place (`linked`), of an attempt that exited by itself, proves that it did not:
/// an unreadable or deleted report, or an attempt killed by a signal, proves nothing.
fn command_started(text: Option<&str>, linked: bool, killed: bool) -> bool {
    text != Some("") || !linked || killed
}

/// How far below the limit a peak may be and still count as reaching it: the kernel
/// charges and fails in pages and huge pages, so `memory.peak` of a tree killed at the
/// limit can sit just under `MemoryMax`.
fn peak_slack(limit: u64) -> u64 {
    (limit / 100).clamp(2 << 20, 64 << 20)
}

/// Whether a scope run reached its memory limit: the kernel counted an OOM kill (of a
/// process or a group) and the scope's own limit was hit, or the command died of SIGKILL, not sent by the cap, with its
/// peak at the limit (the kill is counted in `memory.events` after the victim is
/// signalled, so the reporter can read the counters before the count lands).
fn scope_memory_limit(r: &Report, o: &CapOutcome, limit: u64) -> bool {
    if r.oom_kills > 0 || r.group_kills > 0 {
        // A kill for an enclosing slice or the host is counted here too (hgl-ai#3004).
        // Only the local counters tell; without them the kill counts as the cap's.
        return !r.local_kills_reported || r.local_oom;
    }
    let killed_by_us = o.time_limit || o.stopped;
    o.command_signal == Some(libc::SIGKILL)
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
    cgroup_walk(dir).0
}

/// [`cgroup_procs`], and whether that is all of them. A cgroup below `dir` that is removed
/// meanwhile held none, but one that is there must be readable; `dir` itself must be there.
fn cgroup_walk(dir: &Path) -> (Vec<u32>, bool) {
    let gone = |d: &Path| {
        d != dir
            && d.symlink_metadata()
                .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
    };
    let mut whole = true;
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    let mut seen = 0;
    while let Some(d) = stack.pop() {
        seen += 1;
        if seen > 4096 {
            whole = false;
            break;
        }
        match read_limited(d.join("cgroup.procs"), LIST_READ) {
            Ok(text) => {
                whole &= (text.len() as u64) < LIST_READ;
                out.extend(text.lines().filter_map(|l| l.trim().parse::<u32>().ok()));
            }
            Err(_) => whole &= gone(&d),
        }
        match std::fs::read_dir(&d) {
            Ok(entries) => {
                for entry in entries {
                    match entry.and_then(|e| Ok((e.file_type()?, e.path()))) {
                        Ok((kind, path)) if kind.is_dir() => stack.push(path),
                        Ok(_) => {}
                        Err(_) => whole &= gone(&d),
                    }
                }
            }
            Err(_) => whole &= gone(&d),
        }
    }
    (out, whole)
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

/// Reap the exited orphans that this process adopted, so that a command that waits for
/// one to go does not wait for ever (hgl-ai#3002). The leader is left unreaped for
/// [`drain_session`]. Only for the supervisor that owns every child of its process.
#[cfg(target_os = "linux")]
fn reap_adopted(leader: u32, mut author: Option<&mut cpu::AuthorSlice>) -> io::Result<()> {
    loop {
        // SAFETY: a zeroed siginfo_t is valid; waitid only writes it, and WNOWAIT leaves
        // the child to be reaped.
        let (r, pid) = unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            let r = libc::waitid(
                libc::P_ALL,
                0,
                &mut info,
                libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
            );
            (r, info.si_pid())
        };
        if r != 0 {
            let e = io::Error::last_os_error();
            match e.raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(libc::ECHILD) => return Ok(()),
                _ => return Err(e),
            }
        }
        // An exited leader hides the orphans behind it; the next pass drains them.
        if pid == 0 || pid as u32 == leader {
            return Ok(());
        }
        if let Some(owner) = author.as_deref_mut()
            && owner.helper_pid() == Some(pid as u32)
        {
            owner.settle();
            if owner.helper_pid().is_some() {
                return Ok(());
            }
        } else {
            reap(pid as u32);
        }
    }
}

/// Reap child `pid` if it has exited.
fn reap(pid: u32) {
    // SAFETY: a null status is allowed; WNOHANG never blocks.
    unsafe { libc::waitpid(pid as libc::pid_t, std::ptr::null_mut(), libc::WNOHANG) };
}

/// Snapshot after the last reap. The helper stays owned (and its PID reserved)
/// throughout each walk, including the entire drain of the command.
#[derive(Clone, Copy, Default)]
struct Membership {
    subreaper: bool,
    helper: Option<u32>,
}

/// Drain the session and detached members of the supervised tree. The
/// unreaped leader reserves its session ID until cleanup finishes. Whether KILL was sent;
/// an error when nothing shows it drained: the process list still failed at the end, or a
/// process outlasted KILL.
fn drain_session(
    sid: u32,
    grace: Duration,
    membership: Membership,
    scope: Option<&Path>,
) -> io::Result<bool> {
    let members = || -> io::Result<Vec<procs::Process>> {
        let mut processes = procs::list()?;
        processes.retain(|p| Some(p.pid) != membership.helper);
        if membership.subreaper {
            // The unreaped leader would hide these from [`reap_adopted`].
            for p in processes.iter().filter(|p| p.zombie && p.pid != sid) {
                if p.ppid == std::process::id() {
                    reap(p.pid);
                }
            }
        }
        let table = processes.iter().map(|p| (p.pid, (p.ppid, p.rss))).collect();
        let tree = tree_pids(&table, sid, membership, scope);
        let mut session = Vec::new();
        let mut detached = Vec::new();
        for p in processes.into_iter().filter(|p| p.pid != sid && !p.zombie) {
            let Ok(handle) = procs::Process::open(p.pid) else {
                continue;
            };
            if handle.session().is_ok_and(|s| s == sid) {
                session.push(handle);
            } else if tree.contains(&p.pid) {
                detached.push(handle);
            }
        }
        if !detached.is_empty() {
            // Recheck membership after pinning, in case a PID was reused.
            let current = tree_pids(&process_table()?, sid, membership, scope);
            session.extend(detached.into_iter().filter(|h| current.contains(&h.pid())));
        }
        Ok(session)
    };
    draining::term_then_kill(
        members,
        |p: &procs::Process, sig| {
            let _ = p.signal(sig);
        },
        grace,
        &draining::Polling::start(),
    )
}

/// [`drain_session`] where the enclosing sandbox refuses process information: a cap in a
/// single-user run on macOS (hgl-ai#5423). `leader` has exited and leads its group. It is
/// reaped first (its status stays in `leader`): systems differ on what a signal to a
/// group of zombies returns. While the group has a member the kernel gives its id to no
/// other process, and only ESRCH shows that it has none: any other error is a failed
/// look. A process that left the group is not seen here: the outer cap finds it by its
/// profile and drains it.
fn drain_group(leader: &mut std::process::Child, grace: Duration) -> io::Result<bool> {
    let group = libc::pid_t::try_from(leader.id())
        .map_err(|_| io::Error::from_raw_os_error(libc::ESRCH))?;
    leader.wait()?;
    let signal = |sig| {
        // SAFETY: killpg has no memory-safety preconditions.
        if unsafe { libc::killpg(group, sig) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    };
    draining::term_then_kill(
        || match signal(0) {
            Ok(()) => Ok(vec![()]),
            Err(e) if e.raw_os_error() == Some(libc::ESRCH) => Ok(Vec::new()),
            Err(e) => Err(e),
        },
        |_, sig| {
            let _ = signal(sig);
        },
        grace,
        &draining::Polling::start(),
    )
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
/// left alone (and with it the group, which it leads). An error when the process list
/// failed and descendants may have been missed: the others have had the signal.
fn signal_tree(
    root: u32,
    cgroup: Option<&Path>,
    sig: libc::c_int,
    spare: Option<u32>,
    pgid: Option<u32>,
    membership: Membership,
) -> io::Result<()> {
    let (mut pids, missed) = signal_targets(process_table(), root, membership, cgroup);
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
    missed.map_or(Ok(()), Err)
}

/// The processes a signal to the tree goes to. Without a process list these are the root,
/// which is this process's unreaped child, and the cgroup's members; the list's error comes
/// with them unless the cgroup, read whole, accounts for the tree.
fn signal_targets(
    table: io::Result<HashMap<u32, (u32, u64)>>,
    root: u32,
    membership: Membership,
    cgroup: Option<&Path>,
) -> (HashSet<u32>, Option<io::Error>) {
    let (mut pids, missed) = match table {
        Ok(table) => (tree_pids(&table, root, membership, cgroup), None),
        Err(e) => {
            let (members, whole) = cgroup.map(cgroup_walk).unwrap_or_default();
            let mut pids = HashSet::from([root]);
            pids.extend(members);
            (pids, (!whole).then_some(e))
        }
    };
    if let Some(pid) = membership.helper {
        pids.remove(&pid);
    }
    (pids, missed)
}

fn tree_pids(
    table: &HashMap<u32, (u32, u64)>,
    root: u32,
    membership: Membership,
    cgroup: Option<&Path>,
) -> HashSet<u32> {
    let mut pids: HashSet<_> = members_in(table, root, membership).into_iter().collect();
    if let Some(dir) = cgroup {
        pids.extend(cgroup_procs(dir));
    }
    pids
}

/// `pid -> (ppid, resident bytes)` for every process visible here.
fn process_table() -> io::Result<HashMap<u32, (u32, u64)>> {
    Ok(procs::list()?
        .into_iter()
        .map(|p| (p.pid, (p.ppid, p.rss)))
        .collect())
}

fn descendants_in(table: &HashMap<u32, (u32, u64)>, root: u32, exclude: Option<u32>) -> Vec<u32> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for (&pid, &(ppid, _)) in table {
        if Some(pid) != exclude {
            children.entry(ppid).or_default().push(pid);
        }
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

fn members_in(table: &HashMap<u32, (u32, u64)>, root: u32, membership: Membership) -> Vec<u32> {
    if membership.subreaper {
        // This supervisor runs just one command. Its direct children also
        // include orphans reparented to it, even after a new setsid().
        descendants_in(table, std::process::id(), membership.helper)
            .into_iter()
            .skip(1)
            .collect()
    } else {
        descendants_in(table, root, membership.helper)
    }
}

/// The tree's members and their summed resident memory.
fn tree_rss(root: u32, membership: Membership) -> io::Result<(Vec<u32>, u64)> {
    let table = process_table()?;
    let members = members_in(&table, root, membership);
    let rss = members
        .iter()
        .filter_map(|p| table.get(p))
        .map(|(_, r)| r)
        .sum();
    Ok((members, rss))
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

/// Whether a signal to stop came and was not yet forwarded.
fn signalled() -> bool {
    RECEIVED.load(Ordering::SeqCst) != 0
}

/// Holds the handlers of [`catch_signals`].
#[must_use]
pub struct Signals {
    _forwarding: Forwarding,
}

/// Catch INT, TERM and HUP before the command starts: one that comes meanwhile ends the
/// wait for the host, or is forwarded to the command by [`run_command`]. A caller may start
/// cap with TERM ignored, so the default action would not do.
pub fn catch_signals() -> Signals {
    Signals {
        _forwarding: Forwarding::install(),
    }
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

/// Run a command under the detected method and report its outcome on stderr.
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
    /// How long the last processes may take to exit before the slice is left to them.
    pub slice_wait: Duration,
}

/// [`run`] for a cap the host has admitted. The caps inside it take no share of their own,
/// so their sum must stay within its size: they join a slice of this cap that has its
/// limit. Without a slice each of them needs a share too (`host::Nested::Loose`).
pub fn run_admitted(spec: &CapSpec, argv: &[OsString], share: &Admitted) -> io::Result<i32> {
    run_in(spec, Method::detect(), argv, Some(share))
}

fn run_in(
    spec: &CapSpec,
    method: Method,
    argv: &[OsString],
    share: Option<&Admitted>,
) -> io::Result<i32> {
    let Some((program, args)) = argv.split_first() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "no command to run",
        ));
    };
    RECEIVED.store(0, Ordering::SeqCst);
    run_prepared(
        spec,
        method,
        Command::new(program).args(args),
        SoftLimits::default(),
        None,
        Place {
            admitted: share.cloned(),
            share: None,
            held_step: host::DEFAULT_HELD_STEP,
            waited_ms: 0,
            record: None,
        },
        false,
    )
}

/// Host admission state carried into a supervised command run so the share can be updated
/// with sampled held memory and `waited_ms` reported in the v3 `result` line.
pub struct RunAdmission<'a> {
    pub share: Option<&'a mut host::Share>,
    pub waited_ms: u64,
}

/// Where a command runs: the share of the host its cap has, and the file that names its
/// slice before it starts ([`run_recorded`]).
struct Place<'a> {
    admitted: Option<Admitted>,
    share: Option<&'a mut host::Share>,
    held_step: u64,
    waited_ms: u64,
    record: Option<&'a Path>,
}

/// A prepared command, possibly wrapped by a sandbox. Keep the launch alive
/// through supervision, including a scope startup retry. `share` is what the host gave it,
/// as for [`run_admitted`].
pub fn run_command(
    spec: &CapSpec,
    method: Method,
    base: &Command,
    soft: SoftLimits,
    sandbox: Option<&sandbox::Launch>,
    share: Option<&Admitted>,
) -> io::Result<i32> {
    let place = Place {
        admitted: share.cloned(),
        share: None,
        held_step: host::DEFAULT_HELD_STEP,
        waited_ms: 0,
        record: None,
    };
    run_alone(spec, method, base, soft, sandbox, place)
}

/// [`run_command`] in a slice of this cap, which the file `record` names before the command
/// starts (`slice_record`). Without that it does not run, and an error says why.
pub fn run_recorded(
    spec: &CapSpec,
    method: Method,
    base: &Command,
    soft: SoftLimits,
    sandbox: Option<&sandbox::Launch>,
    share: Option<&Admitted>,
    record: &Path,
) -> io::Result<i32> {
    let place = Place {
        admitted: share.cloned(),
        share: None,
        held_step: host::DEFAULT_HELD_STEP,
        waited_ms: 0,
        record: Some(record),
    };
    run_alone(spec, method, base, soft, sandbox, place)
}

/// [`run_command`] / [`run_recorded`] with a live [`host::Share`] updated with sampled held
/// memory and `waited_ms` reported in the `cmd.cap.run.v3` result line.
pub fn run_with_admission(
    spec: &CapSpec,
    method: Method,
    base: &Command,
    soft: SoftLimits,
    sandbox: Option<&sandbox::Launch>,
    admission: RunAdmission<'_>,
    record: Option<&Path>,
) -> io::Result<i32> {
    let admitted = admission.share.as_deref().map(host::Share::admitted);
    let held_step = admission
        .share
        .as_deref()
        .map_or(host::DEFAULT_HELD_STEP, host::Share::held_step);
    let place = Place {
        admitted,
        share: admission.share,
        held_step,
        waited_ms: admission.waited_ms,
        record,
    };
    run_alone(spec, method, base, soft, sandbox, place)
}

fn run_alone(
    spec: &CapSpec,
    method: Method,
    base: &Command,
    soft: SoftLimits,
    sandbox: Option<&sandbox::Launch>,
    place: Place,
) -> io::Result<i32> {
    // Only the standalone command owns every child of this process.
    #[cfg(target_os = "linux")]
    // SAFETY: changes orphan adoption for this single-command supervisor only.
    if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let subreaper = cfg!(target_os = "linux");
    run_prepared(spec, method, base, soft, sandbox, place, subreaper)
}

/// Cap's own failure before the command started, where it may not run another way.
fn not_run(why: impl std::fmt::Display) -> io::Error {
    io::Error::other(format!("{why}; the command did not run"))
}

/// The exit status and the words for a command that could not be started.
fn exec_error(e: &io::Error) -> (i32, String) {
    match e.kind() {
        io::ErrorKind::NotFound => (127, "command not found".to_string()),
        io::ErrorKind::PermissionDenied => (126, "permission denied".to_string()),
        _ => (126, e.to_string()),
    }
}

fn run_prepared(
    spec: &CapSpec,
    method: Method,
    base: &Command,
    soft: SoftLimits,
    sandbox: Option<&sandbox::Launch>,
    mut place: Place<'_>,
    subreaper: bool,
) -> io::Result<i32> {
    let record = place.record;
    if record.is_some() && method != Method::Scope {
        return Err(not_run(
            "a slice record needs the user's systemd, which starts no scope here",
        ));
    }
    // Steps inherit this limit: parallel test and build steps exhaust a low soft
    // RLIMIT_NOFILE even when the host allows far more (hgl-ai#1157, hgl-ai#1146).
    if let Err(e) = nofile::raise() {
        eprintln!(
            "{PREFIX}: cannot raise the soft file-descriptor limit ({e}); steps keep the current limit"
        );
    }
    let program = base.get_program();
    let forwarding = Forwarding::install();
    let mut cap_slice = None;
    let mut author = None;
    let own = match (method, place.admitted.as_ref()) {
        (Method::Scope, Some(s)) => Some((s.id.clone(), s.slice_wait)),
        // A cap inside another, or in an admitted step, has a slice only to be recorded.
        #[cfg(target_os = "linux")]
        (Method::Scope, None) if record.is_some() => Some(host::unshared()),
        _ => None,
    };
    if let Some((id, wait)) = own {
        author = cpu::author_run().then(cpu::AuthorSlice::start);
        let common = author.as_ref().map(cpu::AuthorSlice::name);
        let Some(name) = make_cap_slice(&id, spec, common) else {
            if record.is_some() {
                return Err(not_run("could not make a slice for this cap"));
            }
            eprintln!("{PREFIX}: could not make a slice for this cap; it runs without one");
            return run_prepared(spec, Method::Rlimit, base, soft, sandbox, place, subreaper);
        };
        #[cfg(target_os = "linux")]
        if let Some(path) = record
            && let Err(e) = slice_record::record(&name, path)
        {
            // Nothing was started in it.
            systemctl(&["stop", &name]);
            return Err(not_run(e));
        }
        cap_slice = Some((name, wait));
    }
    let mut command = CapCommand::new(*spec, base)
        .method(method)
        .container_session();
    if let Some(s) = &place.admitted {
        let sliced = if cap_slice.is_some() { SLICED } else { "" };
        let name = format!("{}{sliced}", s.share);
        command.envs.push((SHARE_ENV.into(), Some(name.into())));
    }
    command.cap_slice.clone_from(&cap_slice);
    #[cfg(target_os = "linux")]
    {
        command.tied = record.is_some();
    }
    let mut child = match command.spawn_confined(sandbox) {
        Ok(c) => c,
        Err(e) => {
            if let Some((name, wait)) = &cap_slice {
                release_cap_slice(name, slice_group(name), *wait);
            }
            if record.is_some() {
                return Err(not_run(format!("could not start the scope: {e}")));
            }
            let (code, msg) = exec_error(&e);
            eprintln!(
                "{PREFIX}: {}: {msg}",
                program.to_string_lossy().escape_debug()
            );
            return Ok(code);
        }
    };
    if let Some(launch) = sandbox {
        launch.track(&mut child);
    }
    child.subreaper = subreaper;
    child.soft = soft.clone();
    child.author = author;
    #[cfg(target_os = "linux")]
    let refusal = child.refusal.take();
    let outcome =
        child.wait_with_share(Some(&RECEIVED), place.share.as_deref_mut(), place.held_step)?;
    // A signal may have arrived after the supervisor's last check; any signal
    // received means the user ended the run.
    let interrupted = outcome.forwarded || RECEIVED.load(Ordering::SeqCst) != 0;
    drop(forwarding);
    #[cfg(target_os = "linux")]
    let refused = refusal.as_ref().and_then(sandbox::Refusal::calls);
    #[cfg(not(target_os = "linux"))]
    let refused = None;
    #[cfg(target_os = "linux")]
    if let Some((status, message)) = refusal.and_then(sandbox::Refusal::read) {
        eprintln!("{PREFIX}: {message}");
        return Ok(status);
    }
    // Retry without the scope only when the scope itself failed: a run that was
    // interrupted, stopped or reached a limit must not rerun the command (hgl-ai#1140).
    if !outcome.started
        && method == Method::Scope
        && !interrupted
        && !outcome.stopped
        && !outcome.limit_reached()
    {
        if record.is_some() {
            return Err(not_run("the scope failed before the command started"));
        }
        return run_prepared(spec, Method::Rlimit, base, soft, sandbox, place, subreaper);
    }
    use std::io::Write as _;
    let _ = writeln!(
        io::stderr(),
        "{}",
        outcome.result_line(spec, place.waited_ms, refused)
    );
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
    fn only_an_intact_empty_report_proves_that_the_command_did_not_run() {
        assert!(!command_started(Some(""), true, false));
        assert!(command_started(Some("started\n"), true, false));
        // Emptied by the command: what the reporter appended after it still counts.
        assert!(command_started(Some("rc 3\npeak 5\n"), true, false));
        assert!(command_started(Some(""), false, false), "deleted");
        assert!(command_started(Some(""), true, true), "killed");
        assert!(command_started(None, true, false), "unreadable");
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
    fn normal_exit_137_near_the_peak_is_not_a_sigkill() {
        let limit = 100 << 20;
        let report =
            scope_report("started\nrc 137\noom_kill 0\noom_group_kill 0\npeak 103809024\n");
        assert_eq!(report.peak, Some(99 << 20));
        for (raw, expected) in [
            (137 << 8, StepMemory::Within),
            (libc::SIGKILL, StepMemory::Limit),
        ] {
            let mut run = CapOutcome::from_wait(Method::Scope, ExitStatus::from_raw(raw));
            assert_eq!(run.command_status, 137);
            assert_eq!(run.classify_memory(&report, report.peak, limit), expected);
            run.peak_bytes = report.peak;
            run.memory_limit = scope_memory_limit(&report, &run, limit);
            assert_eq!(run.memory_limit, expected == StepMemory::Limit);
            assert_eq!(final_status(&run), 137);
            assert_eq!(
                run.report(&CapSpec::new(limit)).is_empty(),
                !run.memory_limit
            );
        }
    }

    #[test]
    fn a_kill_at_the_peak_is_the_memory_limit() {
        let limit = 100 << 20;
        let killed = CapOutcome::from_wait(Method::Scope, ExitStatus::from_raw(libc::SIGKILL));
        // The runner's case: KILL at exactly the limit, no `oom_kill` counted yet.
        let at = Report {
            started: true,
            peak: Some(limit),
            ..Report::default()
        };
        assert!(scope_memory_limit(&at, &killed, limit));
        let near = Report {
            peak: Some(limit - (1 << 20)),
            ..at
        };
        assert!(scope_memory_limit(&near, &killed, limit));
        let low = Report {
            peak: Some(limit / 2),
            ..Report::default()
        };
        assert!(!scope_memory_limit(&low, &killed, limit));
        assert!(!scope_memory_limit(&at, &outcome(0), limit));
        assert!(!scope_memory_limit(&at, &outcome(143), limit));
        let timed = CapOutcome {
            time_limit: true,
            ..killed
        };
        assert!(
            !scope_memory_limit(&at, &timed, limit),
            "the cap's own KILL"
        );
        let no_peak = Report {
            peak: None,
            ..Report::default()
        };
        assert!(!scope_memory_limit(&no_peak, &killed, limit));
        let group = Report {
            group_kills: 1,
            ..Report::default()
        };
        assert!(scope_memory_limit(&group, &outcome(0), limit));
        assert_eq!(peak_slack(100 << 20), 2 << 20);
    }

    #[test]
    fn a_kill_for_the_slice_or_the_host_is_not_the_memory_limit() {
        let limit = 1 << 30;
        let reached = |text: &str| scope_memory_limit(&scope_report(text), &outcome(137), limit);
        let kill = "started\nrc 137\noom 0\noom_kill 1\n";
        assert!(!reached(&format!(
            "{kill}local oom 0\nlocal oom_kill 1\npeak 135266304\n"
        )));
        assert!(!reached(&format!(
            "{kill}local oom 0\nlocal oom_kill 1\nlocal oom_group_kill 1\n"
        )));
        assert!(reached(&format!("{kill}local oom 1\nlocal oom_kill 1\n")));
        assert!(reached(kill), "no local counters");
    }

    #[test]
    fn a_kill_at_the_limit_of_the_caps_own_slice_is_the_memory_limit() {
        let limit = 1 << 30;
        let kill = "started\nrc 137\noom 0\noom_kill 1\nlocal oom 0\nlocal oom_kill 1\npeak 5\n";
        let with = |events: &str| {
            let mut r = scope_report(kill);
            r.own_slice("oom 1\noom_kill 1\n", events, Some(limit));
            assert_eq!(r.peak, Some(limit));
            scope_memory_limit(&r, &outcome(137), limit)
        };
        assert!(with("low 0\nmax 9\noom 1\noom_kill 0\n"));
        // An outer slice or the host ran out.
        assert!(!with("low 0\nmax 0\noom 0\noom_kill 0\n"));
        assert!(!with(""));
    }

    #[test]
    fn output_is_read_while_another_still_holds_the_pipe() {
        use std::io::Write as _;
        let (mut held, pipe) = std::os::unix::net::UnixStream::pair().unwrap();
        held.write_all(b"/a.slice\n").unwrap();
        assert_eq!(written(pipe).as_deref(), Some("/a.slice\n"));
        drop(held);
    }

    /// The scope of a cap inside is beside this cap's own, in the same slice.
    #[test]
    fn a_kill_in_a_cap_inside_counts_when_the_outer_caps_slice_was_full() {
        let limit = 1 << 30;
        let fine = "started\nrc 0\noom 0\noom_kill 0\nlocal oom 0\nlocal oom_kill 0\npeak 5\n";
        let with = |events: &str, local: &str| {
            let mut r = scope_report(fine);
            r.own_slice(events, local, Some(limit));
            (r.oom_kills, scope_memory_limit(&r, &outcome(0), limit))
        };
        let killed = "oom 1\noom_kill 1\n";
        assert_eq!(with(killed, "oom 1\noom_kill 0\n"), (1, true));
        // The cap inside reached its own, smaller limit.
        assert_eq!(with(killed, "oom 0\noom_kill 0\n"), (0, false));
        // The slice was full, and nothing was killed.
        assert_eq!(with("oom 1\noom_kill 0\n", "oom 1\n"), (0, false));
    }

    #[test]
    fn peak_slack_is_bounded() {
        assert_eq!(peak_slack(100 << 20), 2 << 20);
        assert_eq!(peak_slack(64 << 30), 64 << 20);
    }

    fn outcome(command_status: i32) -> CapOutcome {
        CapOutcome::from_wait(Method::Scope, ExitStatus::from_raw(command_status << 8))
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
        let outside = CapOutcome {
            memory_limit: false,
            ..mem.clone()
        };
        assert_eq!(
            outside.report(&spec),
            [
                "hgl-ai cap: the kernel killed 2 process(es) of this command, which had not reached its 100M memory limit: an enclosing slice or the host ran out of memory (exit status 137)"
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
        let mut d = descendants_in(&t, 2, None);
        d.sort();
        assert_eq!(d, [2, 3]);
        let mut d = descendants_in(&t, 1, None);
        d.sort();
        assert_eq!(d, [1, 2, 3, 4]);
    }

    #[test]
    fn drain_includes_adopted_subtrees_and_nested_scope_members() {
        let supervisor = std::process::id();
        let leader = supervisor + 1;
        let adopted = supervisor + 2;
        let worker = supervisor + 3;
        let scoped = supervisor + 4;
        let helper = supervisor + 5;
        let table = HashMap::from([
            (leader, (supervisor, 0)),
            (adopted, (supervisor, 0)),
            (worker, (adopted, 0)),
            (scoped, (0, 0)),
            (helper, (supervisor, 100)),
            (supervisor + 6, (helper, 200)),
        ]);
        let scope = tempfile::tempdir().unwrap();
        let nested = scope.path().join("child.scope");
        std::fs::create_dir(&nested).unwrap();
        std::fs::write(nested.join("cgroup.procs"), format!("{scoped}\n")).unwrap();
        let membership = Membership {
            subreaper: true,
            helper: Some(helper),
        };
        let expected = HashSet::from([leader, adopted, worker, scoped]);
        assert_eq!(
            tree_pids(&table, leader, membership, Some(scope.path())),
            expected
        );
        let (targets, missed) = signal_targets(Ok(table), leader, membership, Some(scope.path()));
        assert!(missed.is_none());
        assert_eq!(targets, expected);
    }

    #[test]
    fn a_signal_without_a_process_list_reaches_what_is_known_and_reports_the_gap() {
        let failed = || Err(io::Error::from_raw_os_error(libc::ENOMEM));
        for subreaper in [false, true] {
            let (pids, missed) = signal_targets(
                failed(),
                7,
                Membership {
                    subreaper,
                    helper: None,
                },
                None,
            );
            assert_eq!(pids, HashSet::from([7]));
            assert!(missed.is_some());
        }
        // The scope's cgroup lists every descendant.
        let scope = tempfile::tempdir().unwrap();
        std::fs::write(scope.path().join("cgroup.procs"), "8\n").unwrap();
        let (pids, missed) = signal_targets(failed(), 7, Membership::default(), Some(scope.path()));
        assert_eq!((pids, missed.is_none()), (HashSet::from([7, 8]), true));
        // A cgroup that cannot be read whole accounts for nothing: it is missing, or one
        // that is there has no process list, or an unreadable one.
        let (pids, missed) = signal_targets(
            failed(),
            7,
            Membership::default(),
            Some(&scope.path().join("gone.scope")),
        );
        assert_eq!((pids, missed.is_some()), (HashSet::from([7]), true));
        let nested = scope.path().join("nested.scope");
        for dir in [nested.clone(), nested.join("cgroup.procs")] {
            std::fs::create_dir(dir).unwrap();
            let (pids, missed) =
                signal_targets(failed(), 7, Membership::default(), Some(scope.path()));
            assert_eq!((pids, missed.is_some()), (HashSet::from([7, 8]), true));
        }
        let table = HashMap::from([(7, (1, 0)), (8, (7, 0)), (9, (1, 0))]);
        let (pids, missed) = signal_targets(Ok(table), 7, Membership::default(), None);
        assert_eq!((pids, missed.is_none()), (HashSet::from([7, 8]), true));
    }

    crate::integration_items!("src_lib_tests.rs");
}

include!("../../../ci/v3-unit.rs");
