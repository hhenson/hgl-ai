//! Diagnostic health checks (`hgl-ai cap health [--json] [--profile NAME]`, `health.v1`).
//!
//! Reports active `[cap]` host settings, detected enforcement method, and platform
//! sandbox readiness without spawning any external commands.

use crate::host::{self, SharesSummary};
use crate::sandbox::Profile;
use crate::settings::{CapSettings, SettingsLoad, inspect};
use hgl_ai_kit::way::{self, Check};
use serde_json::Value;
use std::path::Path;

/// Unit name reported in `health.v1`.
pub const UNIT: &str = "cap";
/// Unit version reported in `health.v1`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Minimum Landlock ABI version required on Linux (Linux 6.12: filesystem + signal scope).
pub const REQUIRED_LANDLOCK_ABI: u32 = 6;

/// Detected enforcement method without spawning external commands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MethodProbe {
    /// Linux static prerequisites for systemd user scopes are met (launch probe not run).
    ScopeUnconfirmed,
    /// Linux user systemd bus accept queue was full on nonblocking connect; method unconfirmed.
    LinuxBusBusy,
    /// Linux fallback to per-process `RLIMIT_AS` + sampled watchdog, with reason.
    LinuxRlimit(String),
    /// macOS native per-process `RLIMIT_AS` + sampled watchdog.
    MacOsRlimit,
    /// Other Unix fallback.
    OtherRlimit,
}

/// Outcome of a non-mutating NULL-pointer `SYS_seccomp` prerequisite probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyscallProbe {
    /// `EFAULT`: the NULL syscall reached the kernel loader (real install unconfirmed).
    ReachedKernel,
    /// Unexpected nonnegative return from an enclosing policy; inconclusive.
    Inconclusive(String),
    /// Syscall rejected with an errno by the kernel or an enclosing policy.
    Denied(String),
}

/// macOS Seatbelt stack mode detected from `HOME` and `HGL_AI_NOTE_ENDPOINT`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MacOsStack {
    MultiUser,
    SingleUser { seat_port: u16 },
}

/// Platform sandbox readiness probe result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SandboxProbe {
    Linux {
        arch: &'static str,
        landlock_abi: Result<u32, String>,
        seccomp_arch: bool,
        seccomp_status: Option<(u32, Option<u32>)>,
        seccomp_install: SyscallProbe,
        sockets_kernel: Result<(), String>,
        sockets_listener: SyscallProbe,
        sockets_unix: Result<(), String>,
    },
    MacOs {
        exec_path: &'static str,
        exec_ready: bool,
        confined: Result<bool, String>,
        stack: Result<MacOsStack, String>,
    },
    Unsupported(&'static str),
}

/// Snapshot of host admission shares and memory, collected read-only without locks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SharesProbe {
    /// Host admission is disabled (macOS with `cap.shares_dir` unset, or unsupported OS).
    Disabled {
        count: &'static str,
        available: Option<u64>,
        reserve: u64,
    },
    /// Active shares and both `size` and `held` sums side by side.
    Active {
        count: &'static str,
        running: usize,
        waiting: usize,
        size_counted: u64,
        size_total: u64,
        held_counted: u64,
        held_charged: u64,
        held_growth: u64,
        held_total: u64,
        available: Option<u64>,
        reserve: u64,
        available_holdback: u64,
    },
    /// Reading or parsing shares failed.
    Error {
        reason: String,
        /// `true` when an unreadable share entry would fail host admission closed.
        blocks_admission: bool,
    },
}

impl SharesProbe {
    fn from_summary(summary: SharesSummary, available: Option<u64>) -> Self {
        Self::Active {
            count: summary.count.as_str(),
            running: summary.running,
            waiting: summary.waiting,
            size_counted: summary.size_counted,
            size_total: summary.size_total,
            held_counted: summary.held.counted,
            held_charged: summary.held.charged,
            held_growth: summary.held.growth,
            held_total: summary.held_total,
            available,
            reserve: summary.reserve,
            available_holdback: summary.held.regrowth,
        }
    }
}

/// Format a [`SharesProbe`] into a `health.v1` check showing both `size` and `held` sums.
pub fn check_shares(probe: &SharesProbe) -> Check {
    let check = match probe {
        SharesProbe::Disabled {
            count,
            available,
            reserve,
        } => {
            let avail = available.map_or_else(String::new, |a| {
                format!(
                    " available={} reserve={}",
                    host::tenths(a, false),
                    host::tenths(*reserve, false)
                )
            });
            Check::ok(
                "shares",
                format!("count={count} admission=off (cap.shares_dir unset){avail}"),
            )
        }
        SharesProbe::Active {
            count,
            running,
            waiting,
            size_counted,
            size_total,
            held_counted,
            held_charged,
            held_growth,
            held_total,
            available,
            reserve,
            available_holdback,
        } => {
            let size = format!(
                "{}/{}",
                host::tenths(*size_counted, true),
                host::tenths(*size_total, false)
            );
            let held = format!(
                "{}/{}",
                host::tenths(*held_counted, true),
                host::tenths(*held_total, false)
            );
            let avail =
                available.map_or_else(|| "unavailable".to_owned(), |a| host::tenths(a, false));
            Check::ok(
                "shares",
                format!(
                    "count={count} running={running} waiting={waiting} \
                     size={size} held={held} (charged={} growth={}) \
                     available={avail} reserve={} holdback={}",
                    host::tenths(*held_charged, true),
                    host::tenths(*held_growth, true),
                    host::tenths(*reserve, false),
                    host::tenths(*available_holdback, true),
                ),
            )
        }
        SharesProbe::Error {
            reason,
            blocks_admission: true,
        } => Check::fail(
            "shares",
            reason.clone(),
            "restore host cap share access and inspect active shares; admission fails closed otherwise",
        ),
        SharesProbe::Error {
            reason,
            blocks_admission: false,
        } => Check::warn("shares", reason.clone(), "verify access to host cap shares"),
    };
    sanitize_check(check)
}

fn resolve_admission_settings(
    host_file: Option<&Path>,
) -> (Option<std::path::PathBuf>, host::Settings) {
    let path = host_file
        .map(Path::to_path_buf)
        .or_else(|| hgl_ai_kit::settings::default_path().ok());
    let settings = host::inspect_settings(path.as_deref())
        .unwrap_or_else(|_| host::inspect_settings(None).expect("good defaults"));
    (path, settings)
}

#[cfg(target_os = "linux")]
fn probe_shares(host_file: Option<&Path>) -> SharesProbe {
    let (_, settings) = resolve_admission_settings(host_file);
    let ram = host::host_ram().ok();
    let available = host::host_available().ok();
    let names = match host::read_shares_linux() {
        Ok(names) => names,
        Err(e) => {
            return SharesProbe::Error {
                reason: format!("cannot read /proc/net/unix: {e}"),
                blocks_admission: !host::confined(),
            };
        }
    };
    match host::summarize_share_names(names, &settings, ram) {
        Ok(summary) => SharesProbe::from_summary(summary, available),
        Err(e) => SharesProbe::Error {
            reason: e.to_string(),
            blocks_admission: true,
        },
    }
}

#[cfg(target_os = "macos")]
fn probe_shares(host_file: Option<&Path>) -> SharesProbe {
    let (path, settings) = resolve_admission_settings(host_file);
    let available = host::host_available().ok();
    let dir = match host::shares_dir(path.as_deref()) {
        host::SharesDir::Missing | host::SharesDir::Unset => {
            return SharesProbe::Disabled {
                count: settings.count.as_str(),
                available,
                reserve: settings.reserve,
            };
        }
        host::SharesDir::Denied(reason) => {
            return SharesProbe::Error {
                reason,
                blocks_admission: !host::confined(),
            };
        }
        host::SharesDir::Invalid(reason) => {
            return SharesProbe::Error {
                reason,
                blocks_admission: true,
            };
        }
        host::SharesDir::Set(dir) => dir,
    };
    let confined = host::confined_in(&dir);
    probe_shares_in(&dir, &settings, host::host_ram().ok(), available, confined)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn probe_shares(host_file: Option<&Path>) -> SharesProbe {
    let (_, settings) = resolve_admission_settings(host_file);
    SharesProbe::Disabled {
        count: settings.count.as_str(),
        available: None,
        reserve: settings.reserve,
    }
}

#[cfg(any(target_os = "macos", test))]
fn probe_shares_in(
    dir: &Path,
    settings: &host::Settings,
    ram: Option<u64>,
    available: Option<u64>,
    confined: bool,
) -> SharesProbe {
    let names = match host::read_shares_in(dir) {
        Ok(names) => names,
        Err(e) => {
            return SharesProbe::Error {
                reason: format!("cannot read shares in {}: {e}", display_path(dir)),
                blocks_admission: !confined,
            };
        }
    };
    match host::summarize_share_names(names, settings, ram) {
        Ok(summary) => SharesProbe::from_summary(summary, available),
        Err(e) => SharesProbe::Error {
            reason: e.to_string(),
            blocks_admission: true,
        },
    }
}

/// Escape control characters and Unicode line separators so displayed paths or errors
/// cannot forge check lines or inject terminal control sequences.
pub(crate) fn sanitize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}') {
            out.extend(ch.escape_debug());
        } else {
            out.push(ch);
        }
    }
    out
}

fn sanitize_check(mut check: Check) -> Check {
    check.detail = sanitize(&check.detail);
    check.fix = check.fix.map(|f| sanitize(&f));
    check
}

fn display_path(path: &Path) -> String {
    sanitize(&path.display().to_string())
}

/// Inspect `[cap]` host settings at `host_file`, or fall back to the default host file.
pub fn check_settings(host_file: Option<&Path>) -> Check {
    if let Some(path) = host_file {
        let shown = display_path(path);
        return sanitize_check(match inspect(path) {
            SettingsLoad::Loaded(settings) => {
                Check::ok("settings", format!("{} ({shown})", settings.summary()))
            }
            SettingsLoad::Absent(settings) => Check::warn(
                "settings",
                format!(
                    "host file not found at {shown}; defaults active: {}",
                    settings.summary()
                ),
                "create the host file or check --host-file",
            ),
            SettingsLoad::Invalid(why) => {
                Check::fail("settings", sanitize(&why), "correct [cap] in the host file")
            }
        });
    }

    sanitize_check(match hgl_ai_kit::settings::default_path() {
        Ok(path) => {
            let shown = display_path(&path);
            match inspect(&path) {
                SettingsLoad::Loaded(settings) => {
                    Check::ok("settings", format!("{} ({shown})", settings.summary()))
                }
                SettingsLoad::Absent(settings) => {
                    let summary = settings.summary();
                    let detail = format!("defaults (no host file at {shown}); {summary}");
                    Check::ok("settings", detail)
                }
                SettingsLoad::Invalid(why) => {
                    Check::fail("settings", sanitize(&why), "correct [cap] in the host file")
                }
            }
        }
        Err(err) => Check::warn(
            "settings",
            format!(
                "cannot resolve default host file ({err}); defaults active: {}",
                CapSettings::default().summary()
            ),
            "set HGL_AI_HOST_FILE, XDG_CONFIG_HOME or HOME, or pass --host-file",
        ),
    })
}

fn check_method(probe: &MethodProbe) -> Check {
    match probe {
        MethodProbe::ScopeUnconfirmed => Check::ok(
            "method",
            "scope (unconfirmed: executable systemd-run and user bus reachable; no launch probe)",
        ),
        MethodProbe::LinuxBusBusy => Check::warn(
            "method",
            "unconfirmed (user systemd bus busy: nonblocking connect would block)",
            "check user systemd load; runtime Method::detect uses a timed scope launch",
        ),
        MethodProbe::LinuxRlimit(why) => Check::warn(
            "method",
            format!("rlimit ({why})"),
            "start user systemd and ensure executable systemd-run is on PATH for scope limits",
        ),
        MethodProbe::MacOsRlimit => Check::ok(
            "method",
            "rlimit (macos: per-process address-space limit and sampled watchdog)",
        ),
        MethodProbe::OtherRlimit => Check::ok(
            "method",
            "rlimit (per-process address-space limit and sampled watchdog)",
        ),
    }
}

fn check_sandbox(probe: &SandboxProbe) -> Vec<Check> {
    match probe {
        SandboxProbe::Linux {
            arch,
            landlock_abi,
            seccomp_arch,
            seccomp_status,
            seccomp_install,
            sockets_kernel,
            sockets_listener,
            sockets_unix,
        } => {
            let landlock = match landlock_abi {
                Ok(abi) if *abi >= REQUIRED_LANDLOCK_ABI => Check::ok(
                    "landlock",
                    format!("ABI {abi} (required >= {REQUIRED_LANDLOCK_ABI})"),
                ),
                Ok(abi) => Check::fail(
                    "landlock",
                    format!("ABI {abi} is below required ABI {REQUIRED_LANDLOCK_ABI}"),
                    "upgrade to Linux 6.12 or later (Landlock ABI 6)",
                ),
                Err(why) => Check::fail(
                    "landlock",
                    format!("unavailable: {why}"),
                    "enable Landlock on Linux 6.12 or later (Landlock ABI 6)",
                ),
            };

            let seccomp = if !*seccomp_arch {
                Check::fail(
                    "seccomp",
                    format!("no socket filter for architecture {arch}"),
                    "run on x86_64 or aarch64",
                )
            } else {
                match (seccomp_status, seccomp_install) {
                    (Some((mode, Some(filters))), SyscallProbe::ReachedKernel) => Check::ok(
                        "seccomp",
                        format!(
                            "prerequisites met ({arch}, mode={mode}, filters={filters}; \
                             NULL SYS_seccomp reached kernel, real install unconfirmed)"
                        ),
                    ),
                    (Some((mode, Some(filters))), SyscallProbe::Inconclusive(why)) => Check::warn(
                        "seccomp",
                        format!(
                            "kernel configured ({arch}, mode={mode}, filters={filters}), \
                             NULL SYS_seccomp probe inconclusive ({why}); install unconfirmed"
                        ),
                        "verify any enclosing seccomp policy allows SYS_seccomp filter install",
                    ),
                    (Some((mode, Some(filters))), SyscallProbe::Denied(why)) => Check::fail(
                        "seccomp",
                        format!(
                            "kernel configured ({arch}, mode={mode}, filters={filters}), \
                             but SYS_seccomp probe failed here: {why}"
                        ),
                        "remove or relax any enclosing seccomp filter blocking SYS_seccomp",
                    ),
                    (Some((mode, None)), _) => Check::fail(
                        "seccomp",
                        format!("CONFIG_SECCOMP_FILTER unavailable ({arch}, mode={mode})"),
                        "enable CONFIG_SECCOMP_FILTER in the kernel",
                    ),
                    (None, _) => Check::fail(
                        "seccomp",
                        format!("unavailable in /proc/self/status ({arch})"),
                        "enable CONFIG_SECCOMP and CONFIG_SECCOMP_FILTER in the kernel",
                    ),
                }
            };

            let sockets = match (sockets_kernel, sockets_listener, sockets_unix) {
                (Err(why), _, _) => Check::warn(
                    "sockets",
                    format!("kernel PIDFD_THREAD unavailable: {why}"),
                    "upgrade to Linux 6.9 or later for --sockets",
                ),
                (Ok(()), SyscallProbe::Denied(why), _) => Check::warn(
                    "sockets",
                    format!(
                        "kernel PIDFD_THREAD supported, but --sockets unavailable here: \
                         seccomp listener refused ({why})"
                    ),
                    "run outside an enclosing sandbox that restricts seccomp listeners",
                ),
                (Ok(()), SyscallProbe::Inconclusive(why), _) => Check::warn(
                    "sockets",
                    format!(
                        "kernel PIDFD_THREAD supported, but NULL seccomp listener probe \
                         inconclusive ({why}); install unconfirmed"
                    ),
                    "verify enclosing seccomp policy allows SECCOMP_FILTER_FLAG_NEW_LISTENER",
                ),
                (Ok(()), SyscallProbe::ReachedKernel, Err(why)) => Check::warn(
                    "sockets",
                    format!(
                        "kernel PIDFD_THREAD supported, but --sockets unavailable here: \
                         AF_UNIX sockets restricted ({why})"
                    ),
                    "run outside an enclosing sandbox that denies AF_UNIX sockets",
                ),
                (Ok(()), SyscallProbe::ReachedKernel, Ok(())) => Check::ok(
                    "sockets",
                    "--sockets prerequisites met (PIDFD_THREAD, AF_UNIX, \
                     NULL listener reached kernel; real install unconfirmed)",
                ),
            };

            vec![landlock, seccomp, sockets]
        }
        SandboxProbe::MacOs {
            exec_path,
            exec_ready,
            confined,
            stack,
        } => {
            let check = if !*exec_ready {
                Check::fail(
                    "seatbelt",
                    format!("{exec_path} not found or not executable"),
                    "verify /usr/bin/sandbox-exec is present and executable",
                )
            } else {
                match confined {
                    Err(why) => Check::fail(
                        "seatbelt",
                        format!("confinement query failed: {why}"),
                        "verify macOS Seatbelt sandbox_check availability",
                    ),
                    Ok(true) => Check::warn(
                        "seatbelt",
                        format!("ready ({exec_path}), already confined (nested profiles refused)"),
                        "run outside a Seatbelt sandbox to launch sandboxed commands",
                    ),
                    Ok(false) => match stack {
                        Ok(MacOsStack::MultiUser) => Check::ok(
                            "seatbelt",
                            format!("ready ({exec_path}, unconfined, multi-user)"),
                        ),
                        Ok(MacOsStack::SingleUser { seat_port }) => Check::ok(
                            "seatbelt",
                            format!("ready ({exec_path}, single-user, port={seat_port})"),
                        ),
                        Err(why) => Check::fail(
                            "seatbelt",
                            format!("{exec_path} present, stack check failed: {why}"),
                            "check HOME, single-user and HGL_AI_NOTE_ENDPOINT",
                        ),
                    },
                }
            };
            vec![check]
        }
        SandboxProbe::Unsupported(os) => vec![Check::fail(
            "sandbox",
            format!("no sandbox backend for {os}"),
            "run on Linux (Landlock ABI 6) or macOS (Seatbelt)",
        )],
    }
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_seccomp(status: &str) -> Option<(u32, Option<u32>)> {
    let mut mode = None;
    let mut filters = None;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("Seccomp:") {
            mode = rest.trim().parse::<u32>().ok();
        } else if let Some(rest) = line.strip_prefix("Seccomp_filters:") {
            filters = rest.trim().parse::<u32>().ok();
        }
    }
    mode.map(|m| (m, filters))
}

#[cfg(target_os = "linux")]
fn find_executable_on_path(name: &str) -> Result<std::path::PathBuf, &'static str> {
    use std::os::unix::fs::PermissionsExt as _;

    let Some(path) = std::env::var_os("PATH") else {
        return Err("systemd-run not found on PATH");
    };
    let mut saw_non_executable = false;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if let Ok(meta) = candidate.metadata() {
            if meta.is_file() && meta.permissions().mode() & 0o111 != 0 {
                return Ok(candidate);
            }
            saw_non_executable = true;
        }
    }
    if saw_non_executable {
        Err("systemd-run on PATH is not executable")
    } else {
        Err("systemd-run not found on PATH")
    }
}

#[cfg(target_os = "linux")]
fn connect_unix_nonblocking(path: &Path) -> std::io::Result<()> {
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
    use std::os::unix::ffi::OsStrExt as _;

    let bytes = path.as_os_str().as_bytes();
    // SAFETY: zero-initialized sockaddr_un is valid before writing sun_family and sun_path.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.is_empty() || bytes.len() >= addr.sun_path.len() || bytes.contains(&0) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "bus socket path is invalid or too long",
        ));
    }
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (dst, &src) in addr.sun_path.iter_mut().zip(bytes) {
        *dst = src as libc::c_char;
    }
    // SAFETY: creates a nonblocking, close-on-exec Unix stream socket.
    let fd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: fd is a fresh owned descriptor.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let len = std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1;
    // SAFETY: addr is initialized for `len` bytes and owned is an open socket descriptor.
    let rc = unsafe {
        libc::connect(
            owned.as_raw_fd(),
            (&raw const addr).cast::<libc::sockaddr>(),
            len as libc::socklen_t,
        )
    };
    if rc == 0 {
        return Ok(());
    }
    Err(std::io::Error::last_os_error())
}

#[cfg(target_os = "linux")]
pub(crate) fn probe_method() -> MethodProbe {
    use std::os::unix::fs::FileTypeExt as _;
    use std::os::unix::net::UnixDatagram;

    if let Err(reason) = find_executable_on_path("systemd-run") {
        return MethodProbe::LinuxRlimit(reason.into());
    }
    if UnixDatagram::unbound().is_err() {
        return MethodProbe::LinuxRlimit("Unix sockets restricted (sandboxed)".into());
    }
    let bus = crate::runtime_dir().join("bus");
    if !std::fs::metadata(&bus).is_ok_and(|m| m.file_type().is_socket()) {
        return MethodProbe::LinuxRlimit(format!(
            "user systemd bus socket not found at {}",
            display_path(&bus)
        ));
    }
    if let Err(err) = connect_unix_nonblocking(&bus) {
        if matches!(err.raw_os_error(), Some(libc::EAGAIN | libc::EINPROGRESS)) {
            return MethodProbe::LinuxBusBusy;
        }
        return MethodProbe::LinuxRlimit(format!("user systemd bus not reachable: {err}"));
    }
    MethodProbe::ScopeUnconfirmed
}

#[cfg(target_os = "macos")]
pub(crate) fn probe_method() -> MethodProbe {
    MethodProbe::MacOsRlimit
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn probe_method() -> MethodProbe {
    MethodProbe::OtherRlimit
}

#[cfg(target_os = "linux")]
fn map_seccomp_probe(probe: crate::sandbox::SeccompProbe) -> SyscallProbe {
    match probe {
        crate::sandbox::SeccompProbe::ReachedKernel => SyscallProbe::ReachedKernel,
        crate::sandbox::SeccompProbe::Inconclusive(rc) => {
            SyscallProbe::Inconclusive(format!("unexpected return {rc}"))
        }
        crate::sandbox::SeccompProbe::Denied(why) => SyscallProbe::Denied(why),
    }
}

#[cfg(target_os = "linux")]
fn probe_sandbox() -> SandboxProbe {
    use crate::sandbox;

    let landlock_abi = sandbox::landlock_abi().map_err(|e| e.to_string());
    let seccomp_arch = sandbox::seccomp_arch_supported();
    let seccomp_status = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|text| parse_proc_seccomp(&text));
    let seccomp_install = map_seccomp_probe(sandbox::seccomp_filter_installable());
    let sockets_kernel = sandbox::sockets_supported().map_err(|e| e.to_string());
    let sockets_listener = map_seccomp_probe(sandbox::seccomp_listener_installable());
    let sockets_unix = std::os::unix::net::UnixDatagram::unbound()
        .map(drop)
        .map_err(|e| e.to_string());
    SandboxProbe::Linux {
        arch: std::env::consts::ARCH,
        landlock_abi,
        seccomp_arch,
        seccomp_status,
        seccomp_install,
        sockets_kernel,
        sockets_listener,
        sockets_unix,
    }
}

#[cfg(target_os = "macos")]
fn probe_sandbox() -> SandboxProbe {
    use crate::seatbelt::{self, Mode, Stack};
    use std::os::unix::fs::PermissionsExt as _;

    let exec_path = seatbelt::EXEC;
    let exec_ready = Path::new(exec_path)
        .metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    let confined = seatbelt::probe::is_confined().map_err(|e| e.to_string());
    let endpoint = std::env::var_os(seatbelt::ENDPOINT_ENV);
    let stack = seatbelt::service_home()
        .and_then(|home| Stack::detect(&home, endpoint.as_deref()))
        .map(|s| match s.mode {
            Mode::MultiUser => MacOsStack::MultiUser,
            Mode::SingleUser => MacOsStack::SingleUser {
                seat_port: s.seat_port,
            },
        })
        .map_err(|e| e.to_string());
    SandboxProbe::MacOs {
        exec_path,
        exec_ready,
        confined,
        stack,
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn probe_sandbox() -> SandboxProbe {
    SandboxProbe::Unsupported(std::env::consts::OS)
}

fn check_macos_profile(
    name: &str,
    exec_path: &str,
    exec_ready: bool,
    confined: &Result<bool, String>,
    stack: &Result<MacOsStack, String>,
) -> Check {
    if !exec_ready {
        return Check::fail(
            "profile",
            format!("profile {name} cannot run: {exec_path} not found or not executable"),
            "verify /usr/bin/sandbox-exec is present and executable",
        );
    }
    match confined {
        Err(why) => Check::fail(
            "profile",
            format!("profile {name} cannot run: confinement query failed: {why}"),
            "verify macOS Seatbelt sandbox_check availability",
        ),
        Ok(true) => Check::fail(
            "profile",
            format!(
                "profile {name} cannot run: already confined (nested Seatbelt profiles refused)"
            ),
            "run outside a Seatbelt sandbox to launch sandboxed commands",
        ),
        Ok(false) => match stack {
            Ok(MacOsStack::MultiUser) => Check::ok(
                "profile",
                format!("profile {name} ready (seatbelt, {exec_path}, unconfined, multi-user)"),
            ),
            Ok(MacOsStack::SingleUser { seat_port }) => Check::ok(
                "profile",
                format!(
                    "profile {name} ready (seatbelt, {exec_path}, single-user, port={seat_port})"
                ),
            ),
            Err(why) => Check::fail(
                "profile",
                format!("profile {name} cannot run: stack check failed: {why}"),
                "check HOME, single-user and HGL_AI_NOTE_ENDPOINT",
            ),
        },
    }
}

/// Evaluate whether `profile` is runnable from an already-collected [`SandboxProbe`].
pub fn check_profile(profile: Profile, sandbox: &SandboxProbe) -> Check {
    let name = profile.name();
    let SandboxProbe::Linux {
        arch,
        landlock_abi,
        seccomp_arch,
        seccomp_status,
        seccomp_install,
        sockets_listener,
        sockets_unix,
        ..
    } = sandbox
    else {
        let check = match sandbox {
            SandboxProbe::MacOs {
                exec_path,
                exec_ready,
                confined,
                stack,
            } => check_macos_profile(name, exec_path, *exec_ready, confined, stack),
            SandboxProbe::Unsupported(os) => Check::fail(
                "profile",
                format!("profile {name} cannot run: no sandbox backend for {os}"),
                "run on Linux (Landlock ABI 6) or macOS (Seatbelt)",
            ),
            SandboxProbe::Linux { .. } => unreachable!(),
        };
        return sanitize_check(check);
    };

    let mut failures = Vec::new();
    let mut warnings = Vec::new();
    let mut fail_fixes = Vec::new();
    let mut warn_fixes = Vec::new();
    let mut abi = 0;

    match landlock_abi {
        Ok(v) if *v >= REQUIRED_LANDLOCK_ABI => abi = *v,
        Ok(v) => {
            failures.push(format!(
                "Landlock ABI {v} is below required ABI {REQUIRED_LANDLOCK_ABI}"
            ));
            fail_fixes.push("upgrade to Linux 6.12 or later (Landlock ABI 6)");
        }
        Err(why) => {
            failures.push(format!("Landlock unavailable: {why}"));
            fail_fixes.push("enable Landlock on Linux 6.12 or later (Landlock ABI 6)");
        }
    }

    let seccomp_usable = if !*seccomp_arch {
        failures.push(format!("no seccomp socket filter for architecture {arch}"));
        fail_fixes.push("run on x86_64 or aarch64");
        false
    } else {
        match (seccomp_status, seccomp_install) {
            (Some((_, Some(_))), SyscallProbe::ReachedKernel) => true,
            (Some((_, Some(_))), SyscallProbe::Inconclusive(why)) => {
                warnings.push(format!("NULL SYS_seccomp probe inconclusive ({why})"));
                warn_fixes
                    .push("verify any enclosing seccomp policy allows SYS_seccomp filter install");
                true
            }
            (Some((_, Some(_))), SyscallProbe::Denied(why)) => {
                failures.push(format!("SYS_seccomp probe failed: {why}"));
                fail_fixes
                    .push("remove or relax any enclosing seccomp filter blocking SYS_seccomp");
                false
            }
            (Some((mode, None)), _) => {
                failures.push(format!(
                    "CONFIG_SECCOMP_FILTER unavailable ({arch}, mode={mode})"
                ));
                fail_fixes.push("enable CONFIG_SECCOMP_FILTER in the kernel");
                false
            }
            (None, _) => {
                failures.push(format!("seccomp unavailable in /proc/self/status ({arch})"));
                fail_fixes.push("enable CONFIG_SECCOMP and CONFIG_SECCOMP_FILTER in the kernel");
                false
            }
        }
    };

    // The `source` profile installs a seccomp user-notification listener over an
    // AF_UNIX stream socketpair to mediate file mode and timestamp updates (hgl-ai#3573).
    if profile == Profile::Source && seccomp_usable {
        match sockets_listener {
            SyscallProbe::ReachedKernel => {}
            SyscallProbe::Inconclusive(why) => {
                warnings.push(format!("NULL seccomp listener probe inconclusive ({why})"));
                warn_fixes.push(
                    "verify enclosing seccomp policy allows SECCOMP_FILTER_FLAG_NEW_LISTENER",
                );
            }
            SyscallProbe::Denied(why) => {
                failures.push(format!("metadata seccomp listener refused ({why})"));
                fail_fixes
                    .push("run outside an enclosing sandbox that restricts seccomp listeners");
            }
        }
    }
    if profile == Profile::Source
        && let Err(why) = sockets_unix
    {
        let msg = format!("AF_UNIX restricted ({why}); stream socketpair unconfirmed");
        warnings.push(msg);
        let fix = "verify enclosing policy allows AF_UNIX SOCK_STREAM socketpair";
        warn_fixes.push(fix);
    }

    let check = if !failures.is_empty() {
        let reasons = failures.join("; ");
        Check::fail(
            "profile",
            format!("profile {name} cannot run: {reasons}"),
            fail_fixes.join("; "),
        )
    } else if !warnings.is_empty() {
        let reasons = warnings.join("; ");
        Check::warn(
            "profile",
            format!("profile {name} prerequisites unconfirmed: {reasons}"),
            warn_fixes.join("; "),
        )
    } else if profile == Profile::Source {
        Check::ok(
            "profile",
            format!(
                "profile {name} prerequisites met (linux/{arch}, landlock ABI {abi}, \
                 seccomp + metadata listener; real install unconfirmed)"
            ),
        )
    } else {
        Check::ok(
            "profile",
            format!(
                "profile {name} prerequisites met (linux/{arch}, landlock ABI {abi}, \
                 seccomp; real install unconfirmed)"
            ),
        )
    };
    sanitize_check(check)
}

/// Evaluate health checks from supplied probe inputs without touching OS state.
pub fn evaluate(settings: Check, method: MethodProbe, sandbox: SandboxProbe) -> Vec<Check> {
    evaluate_for_profile(settings, method, sandbox, None)
}

/// Evaluate health checks from supplied probe inputs, optionally appending a
/// `"profile"` readiness check for `profile`.
pub fn evaluate_for_profile(
    settings: Check,
    method: MethodProbe,
    sandbox: SandboxProbe,
    profile: Option<Profile>,
) -> Vec<Check> {
    let mut checks = vec![sanitize_check(settings)];
    checks.push(sanitize_check(check_method(&method)));
    checks.extend(check_sandbox(&sandbox).into_iter().map(sanitize_check));
    if let Some(profile) = profile {
        checks.push(check_profile(profile, &sandbox));
    }
    checks
}

/// Evaluate health checks from supplied probe inputs, including host share sums and an
/// optional `"profile"` readiness check.
pub fn evaluate_with_shares(
    settings: Check,
    method: MethodProbe,
    sandbox: SandboxProbe,
    shares: SharesProbe,
    profile: Option<Profile>,
) -> Vec<Check> {
    let mut checks = vec![sanitize_check(settings)];
    checks.push(sanitize_check(check_method(&method)));
    checks.extend(check_sandbox(&sandbox).into_iter().map(sanitize_check));
    checks.push(check_shares(&shares));
    if let Some(profile) = profile {
        checks.push(check_profile(profile, &sandbox));
    }
    checks
}

/// Collect live health checks without spawning external commands.
pub fn collect(host_file: Option<&Path>) -> Vec<Check> {
    collect_for_profile(host_file, None)
}

/// Collect live health checks without spawning external commands, optionally
/// evaluating readiness for a specific sandbox `profile`.
pub fn collect_for_profile(host_file: Option<&Path>, profile: Option<Profile>) -> Vec<Check> {
    evaluate_with_shares(
        check_settings(host_file),
        probe_method(),
        probe_sandbox(),
        probe_shares(host_file),
        profile,
    )
}

/// Render `checks` as a `health.v1` JSON value.
pub fn report(checks: &[Check]) -> Value {
    way::health(UNIT, VERSION, checks)
}

/// Render `checks` as concise human-readable lines.
pub fn format_human(checks: &[Check]) -> String {
    let mut out = format!("{UNIT} {VERSION}");
    for check in checks {
        out.push('\n');
        out.push_str(&sanitize_check(check.clone()).line());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::way::Level;

    #[test]
    fn parse_proc_seccomp_reads_mode_and_filters() {
        let status = "Name:\tcap\nSeccomp:\t2\nSeccomp_filters:\t1\n";
        assert_eq!(parse_proc_seccomp(status), Some((2, Some(1))));
        assert_eq!(parse_proc_seccomp("Seccomp:\t0\n"), Some((0, None)));
        assert_eq!(parse_proc_seccomp("Name:\tcap\n"), None);
    }

    #[test]
    fn control_characters_in_paths_are_escaped_in_details_and_human_output() {
        let dir = tempfile::tempdir().unwrap();
        let forged = dir.path().join("host\nFAIL method: forged\x1b[31m.toml");
        std::fs::write(&forged, "[cap]\ntotal_gib = 100\n").unwrap();

        let check = check_settings(Some(&forged));
        assert_eq!(check.level, Level::Ok);
        let d = &check.detail;
        assert!(!d.contains('\n'), "{d}");
        assert!(!d.contains('\x1b'), "{d}");
        assert!(d.contains("\\nFAIL method: forged"), "{d}");

        let text = format_human(&[check]);
        assert_eq!(text.lines().count(), 2, "{text}");
        assert!(!text.contains('\x1b'), "{text}");
    }

    #[test]
    fn settings_check_validates_all_cap_keys_and_reports_active_values() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("host.toml");

        // Missing explicit --host-file warns and reports active defaults.
        let missing = check_settings(Some(&file));
        assert_eq!(missing.name, "settings");
        assert_eq!(missing.level, Level::Warn);
        let d = &missing.detail;
        assert!(d.contains("count=size"), "{d}");
        assert!(d.contains("total_gib=400"), "{d}");
        assert!(d.contains("growth_percent=25"), "{d}");
        assert!(d.contains("growth_largest_percent=100"), "{d}");
        assert!(d.contains("small_mib=1024"), "{d}");
        assert!(d.contains("alone_percent=50"), "{d}");
        assert!(d.contains("alone_wait=30m"), "{d}");
        assert!(d.contains("socket_calls=128"), "{d}");
        assert!(d.contains("census_limit=1m"), "{d}");
        assert!(d.contains("census_retries=8"), "{d}");
        assert!(missing.fix.is_some());

        // Valid [cap] table passes and reflects all configured values.
        std::fs::write(
            &file,
            "[cap]\n\
             count = \"held\"\n\
             total_gib = 300\n\
             count_percent = 50\n\
             reserve_gib = 16\n\
             start_percent = 20\n\
             growth_percent = 30\n\
             growth_largest_percent = 80\n\
             small_mib = 512\n\
             alone_percent = 60\n\
             alone_wait = \"15m\"\n\
             block_for = \"120s\"\n\
             recheck = \"3s\"\n\
             report_every = \"2m\"\n\
             slice_wait = \"5s\"\n\
             held_step_mib = 128\n\
             socket_calls = 64\n\
             census_limit = \"0\"\n\
             census_retries = 4\n\
             author_cpu_weight = 40\n",
        )
        .unwrap();
        let valid = check_settings(Some(&file));
        assert_eq!(valid.level, Level::Ok);
        assert!(valid.fix.is_none());
        let d = &valid.detail;
        for expected in [
            "count=held",
            "total_gib=300",
            "count_percent=50",
            "reserve_gib=16",
            "start_percent=20",
            "growth_percent=30",
            "growth_largest_percent=80",
            "small_mib=512",
            "alone_percent=60",
            "alone_wait=15m",
            "block_for=2m",
            "recheck=3s",
            "report_every=2m",
            "slice_wait=5s",
            "held_step_mib=128",
            "socket_calls=64",
            "census_limit=0",
            "census_retries=4",
            "author_cpu_weight=40",
        ] {
            assert!(d.contains(expected), "missing {expected} in {d}");
        }

        // Invalid [cap] values fail without leaking raw secret-like values.
        for (bad, forbidden) in [
            ("count = \"secret-mode\"", "secret-mode"),
            ("total_gib = 0", ""),
            ("count_percent = 101", "101"),
            ("start_percent = 101", "101"),
            ("growth_percent = 101", "101"),
            ("growth_largest_percent = 101", "101"),
            ("alone_percent = 0", ""),
            ("alone_percent = 101", "101"),
            ("alone_wait = \"0s\"", "0s"),
            ("alone_wait = \"secret-wait\"", "secret-wait"),
            ("block_for = \"secret-bad\"", "secret-bad"),
            ("recheck = \"0s\"", "0s"),
            ("report_every = \"0\"", ""),
            ("slice_wait = \"9x\"", "9x"),
            ("held_step_mib = 0", ""),
            ("socket_calls = 0", ""),
            ("census_limit = \"secret-census\"", "secret-census"),
            ("census_retries = -1", ""),
            ("author_cpu_weight = 10001", "10001"),
        ] {
            std::fs::write(&file, format!("[cap]\n{bad}\n")).unwrap();
            let check = check_settings(Some(&file));
            assert_eq!(check.level, Level::Fail, "{bad}: {check:?}");
            assert!(check.fix.is_some(), "{bad}");
            assert!(!check.detail.contains('\n'), "{bad}: {}", check.detail);
            if !forbidden.is_empty() {
                assert!(
                    !check.detail.contains(forbidden),
                    "{bad} leaked {forbidden}: {}",
                    check.detail
                );
            }
        }

        // Invalid TOML syntax fails cleanly.
        std::fs::write(&file, "[cap\n").unwrap();
        let syntax = check_settings(Some(&file));
        assert_eq!(syntax.level, Level::Fail);
        assert!(syntax.fix.is_some());
    }

    #[test]
    fn linux_probes_classify_method_landlock_seccomp_and_sockets() {
        let ok = evaluate(
            Check::ok("settings", "defaults"),
            MethodProbe::ScopeUnconfirmed,
            SandboxProbe::Linux {
                arch: "x86_64",
                landlock_abi: Ok(6),
                seccomp_arch: true,
                seccomp_status: Some((2, Some(1))),
                seccomp_install: SyscallProbe::ReachedKernel,
                sockets_kernel: Ok(()),
                sockets_listener: SyscallProbe::ReachedKernel,
                sockets_unix: Ok(()),
            },
        );
        assert!(!way::any_fail(&ok));
        assert!(ok.iter().all(|c| c.level == Level::Ok), "{ok:?}");
        assert!(ok[1].detail.contains("unconfirmed"), "{}", ok[1].detail);
        assert!(ok[3].detail.contains("unconfirmed"), "{}", ok[3].detail);
        assert!(ok[4].detail.contains("unconfirmed"), "{}", ok[4].detail);

        // Busy bus reports unconfirmed method rather than mislabeling as rlimit.
        let busy = evaluate(
            Check::ok("settings", "defaults"),
            MethodProbe::LinuxBusBusy,
            SandboxProbe::Linux {
                arch: "x86_64",
                landlock_abi: Ok(6),
                seccomp_arch: true,
                seccomp_status: Some((2, Some(1))),
                seccomp_install: SyscallProbe::Inconclusive("unexpected return 0".into()),
                sockets_kernel: Ok(()),
                sockets_listener: SyscallProbe::Inconclusive("unexpected return 0".into()),
                sockets_unix: Ok(()),
            },
        );
        assert!(!way::any_fail(&busy));
        assert_eq!(busy[1].level, Level::Warn);
        let d = &busy[1].detail;
        assert!(d.contains("unconfirmed"), "{d}");
        assert!(d.contains("busy"), "{d}");
        assert!(!d.starts_with("rlimit"), "{d}");
        assert_eq!(busy[3].level, Level::Warn);
        assert!(busy[3].detail.contains("inconclusive"), "{busy:?}");
        assert_eq!(busy[4].level, Level::Warn);
        assert!(busy[4].detail.contains("inconclusive"), "{busy:?}");

        // Outer filter blocking SYS_seccomp fails seccomp even when /proc shows filters.
        let blocked_seccomp = evaluate(
            Check::ok("settings", "defaults"),
            MethodProbe::LinuxRlimit("systemd-run on PATH is not executable".into()),
            SandboxProbe::Linux {
                arch: "x86_64",
                landlock_abi: Ok(5),
                seccomp_arch: true,
                seccomp_status: Some((2, Some(1))),
                seccomp_install: SyscallProbe::Denied("Invalid argument (os error 22)".into()),
                sockets_kernel: Ok(()),
                sockets_listener: SyscallProbe::Denied("Permission denied (os error 13)".into()),
                sockets_unix: Ok(()),
            },
        );
        assert!(way::any_fail(&blocked_seccomp));
        let by_name = |name: &str| blocked_seccomp.iter().find(|c| c.name == name).unwrap();
        assert_eq!(by_name("method").level, Level::Warn);
        assert_eq!(by_name("landlock").level, Level::Fail);
        assert_eq!(by_name("seccomp").level, Level::Fail);
        assert!(by_name("seccomp").detail.contains("SYS_seccomp"));
        assert_eq!(by_name("sockets").level, Level::Warn);
        assert!(by_name("sockets").detail.contains("seccomp listener"));

        // Enclosing sandbox denying AF_UNIX warns on sockets while noting kernel PIDFD_THREAD.
        let sandboxed_unix = evaluate(
            Check::ok("settings", "defaults"),
            MethodProbe::LinuxRlimit("Unix sockets restricted (sandboxed)".into()),
            SandboxProbe::Linux {
                arch: "x86_64",
                landlock_abi: Ok(6),
                seccomp_arch: true,
                seccomp_status: Some((2, Some(1))),
                seccomp_install: SyscallProbe::ReachedKernel,
                sockets_kernel: Ok(()),
                sockets_listener: SyscallProbe::ReachedKernel,
                sockets_unix: Err("Permission denied (os error 13)".into()),
            },
        );
        assert!(!way::any_fail(&sandboxed_unix));
        let sockets = sandboxed_unix.iter().find(|c| c.name == "sockets").unwrap();
        assert_eq!(sockets.level, Level::Warn);
        assert!(sockets.detail.contains("PIDFD_THREAD supported"));
        assert!(sockets.detail.contains("AF_UNIX"));

        // Kernel without PIDFD_THREAD reports kernel warning first regardless of listener.
        let no_pidfd = evaluate(
            Check::ok("settings", "defaults"),
            MethodProbe::ScopeUnconfirmed,
            SandboxProbe::Linux {
                arch: "x86_64",
                landlock_abi: Ok(6),
                seccomp_arch: true,
                seccomp_status: Some((2, Some(1))),
                seccomp_install: SyscallProbe::ReachedKernel,
                sockets_kernel: Err("--sockets needs Linux 6.9 or later".into()),
                sockets_listener: SyscallProbe::Denied("Permission denied (os error 13)".into()),
                sockets_unix: Ok(()),
            },
        );
        let sockets = no_pidfd.iter().find(|c| c.name == "sockets").unwrap();
        assert_eq!(sockets.level, Level::Warn);
        assert!(sockets.detail.contains("PIDFD_THREAD unavailable"));
    }

    #[test]
    fn macos_probes_classify_rlimit_and_seatbelt_states() {
        let ready = evaluate(
            Check::ok("settings", "defaults"),
            MethodProbe::MacOsRlimit,
            SandboxProbe::MacOs {
                exec_path: crate::seatbelt::EXEC,
                exec_ready: true,
                confined: Ok(false),
                stack: Ok(MacOsStack::SingleUser { seat_port: 8443 }),
            },
        );
        assert!(!way::any_fail(&ready));
        assert_eq!(ready[1].level, Level::Ok);
        assert!(ready[1].detail.contains("macos"));
        assert_eq!(ready[2].name, "seatbelt");
        assert_eq!(ready[2].level, Level::Ok);
        assert!(ready[2].detail.contains("port=8443"));

        let confined = evaluate(
            Check::ok("settings", "defaults"),
            MethodProbe::MacOsRlimit,
            SandboxProbe::MacOs {
                exec_path: crate::seatbelt::EXEC,
                exec_ready: true,
                confined: Ok(true),
                stack: Err("unused when confined".into()),
            },
        );
        assert!(!way::any_fail(&confined));
        assert_eq!(confined[2].level, Level::Warn);

        let missing = evaluate(
            Check::ok("settings", "defaults"),
            MethodProbe::MacOsRlimit,
            SandboxProbe::MacOs {
                exec_path: crate::seatbelt::EXEC,
                exec_ready: false,
                confined: Ok(false),
                stack: Ok(MacOsStack::MultiUser),
            },
        );
        assert!(way::any_fail(&missing));
        assert_eq!(missing[2].level, Level::Fail);
    }

    #[test]
    fn format_human_and_report_match_health_v1_shape() {
        let checks = vec![
            Check::ok("settings", "defaults"),
            Check::warn("method", "rlimit (sandboxed)", "start user systemd"),
        ];
        let json = report(&checks);
        assert_eq!(json["unit"], UNIT);
        assert_eq!(json["version"], VERSION);
        assert_eq!(json["checks"].as_array().unwrap().len(), 2);

        let text = format_human(&checks);
        assert_eq!(
            text,
            format!(
                "{UNIT} {VERSION}\n\
                 ok   settings: defaults\n\
                 warn method: rlimit (sandboxed); fix: start user systemd"
            )
        );
    }

    struct LinuxFixture {
        arch: &'static str,
        landlock_abi: Result<u32, String>,
        seccomp_arch: bool,
        seccomp_status: Option<(u32, Option<u32>)>,
        seccomp_install: SyscallProbe,
        sockets_kernel: Result<(), String>,
        sockets_listener: SyscallProbe,
        sockets_unix: Result<(), String>,
    }

    impl LinuxFixture {
        fn ready() -> Self {
            Self {
                arch: "x86_64",
                landlock_abi: Ok(6),
                seccomp_arch: true,
                seccomp_status: Some((2, Some(1))),
                seccomp_install: SyscallProbe::ReachedKernel,
                sockets_kernel: Ok(()),
                sockets_listener: SyscallProbe::ReachedKernel,
                sockets_unix: Ok(()),
            }
        }

        fn probe(self) -> SandboxProbe {
            SandboxProbe::Linux {
                arch: self.arch,
                landlock_abi: self.landlock_abi,
                seccomp_arch: self.seccomp_arch,
                seccomp_status: self.seccomp_status,
                seccomp_install: self.seccomp_install,
                sockets_kernel: self.sockets_kernel,
                sockets_listener: self.sockets_listener,
                sockets_unix: self.sockets_unix,
            }
        }
    }

    #[test]
    fn evaluate_for_profile_none_matches_evaluate_exactly() {
        let probe = LinuxFixture::ready().probe();
        let plain = evaluate(
            Check::ok("settings", "defaults"),
            MethodProbe::ScopeUnconfirmed,
            probe.clone(),
        );
        let with_none = evaluate_for_profile(
            Check::ok("settings", "defaults"),
            MethodProbe::ScopeUnconfirmed,
            probe,
            None,
        );
        assert_eq!(with_none, plain);
        assert!(with_none.iter().all(|c| c.name != "profile"));
    }

    #[test]
    fn check_profile_linux_classifies_landlock_seccomp_and_source_listener() {
        use clap::ValueEnum as _;

        // All profiles pass on a ready Linux probe.
        let ready = LinuxFixture::ready().probe();
        for &profile in Profile::value_variants() {
            let check = check_profile(profile, &ready);
            assert_eq!(check.name, "profile");
            assert_eq!(check.level, Level::Ok, "{profile:?}: {check:?}");
            assert!(check.fix.is_none());
            let d = &check.detail;
            assert!(d.contains(profile.name()), "{d}");
            if profile == Profile::Source {
                assert!(d.contains("metadata listener"), "{d}");
            }
        }

        // Denied seccomp listener fails `source` while leaving other profiles ready.
        let no_listener = LinuxFixture {
            sockets_listener: SyscallProbe::Denied("Permission denied (os error 13)".into()),
            sockets_kernel: Err("--sockets needs Linux 6.9 or later".into()),
            sockets_unix: Err("Permission denied (os error 13)".into()),
            ..LinuxFixture::ready()
        }
        .probe();
        let src_fail = check_profile(Profile::Source, &no_listener);
        assert_eq!(src_fail.level, Level::Fail);
        assert!(src_fail.detail.contains("metadata seccomp listener"));
        assert!(src_fail.fix.is_some());
        for profile in [
            Profile::Seat,
            Profile::Build,
            Profile::Fetch,
            Profile::Reviewer,
        ] {
            let ok = check_profile(profile, &no_listener);
            assert_eq!(ok.level, Level::Ok, "{profile:?}: {ok:?}");
        }

        // Inconclusive seccomp listener warns `source` while leaving other profiles ready.
        let maybe_listener = LinuxFixture {
            sockets_listener: SyscallProbe::Inconclusive("unexpected return 0".into()),
            ..LinuxFixture::ready()
        }
        .probe();
        let src_warn = check_profile(Profile::Source, &maybe_listener);
        assert_eq!(src_warn.level, Level::Warn);
        assert!(src_warn.detail.contains("inconclusive"));
        assert!(src_warn.fix.is_some());
        let build_ok = check_profile(Profile::Build, &maybe_listener);
        assert_eq!(build_ok.level, Level::Ok);

        // Restricted AF_UNIX warns `source` independently of listener denial, since the
        // datagram probe cannot distinguish datagram-only vs blanket AF_UNIX denial.
        let unix_restricted = LinuxFixture {
            sockets_unix: Err("Permission denied (os error 13)".into()),
            ..LinuxFixture::ready()
        }
        .probe();
        let src_unix = check_profile(Profile::Source, &unix_restricted);
        assert_eq!(src_unix.level, Level::Warn);
        assert!(src_unix.detail.contains("AF_UNIX"));
        assert!(src_unix.detail.contains("socketpair"));
        assert!(src_unix.fix.is_some());
        for profile in [
            Profile::Seat,
            Profile::Build,
            Profile::Fetch,
            Profile::Reviewer,
        ] {
            let ok = check_profile(profile, &unix_restricted);
            assert_eq!(ok.level, Level::Ok, "{profile:?}: {ok:?}");
        }

        // Missing or old Landlock ABI fails every profile with an actionable fix.
        for bad_abi in [Ok(5), Err("Function not implemented".into())] {
            let probe = LinuxFixture {
                landlock_abi: bad_abi,
                ..LinuxFixture::ready()
            }
            .probe();
            let check = check_profile(Profile::Build, &probe);
            assert_eq!(check.level, Level::Fail);
            assert!(check.detail.contains("Landlock"), "{}", check.detail);
            assert!(check.fix.is_some());
        }

        // Unsupported seccomp arch, missing kernel support, or denied SYS_seccomp fails.
        let bad_arch = LinuxFixture {
            arch: "riscv64",
            seccomp_arch: false,
            ..LinuxFixture::ready()
        }
        .probe();
        let check = check_profile(Profile::Seat, &bad_arch);
        assert_eq!(check.level, Level::Fail);

        let no_filter = LinuxFixture {
            seccomp_status: Some((0, None)),
            ..LinuxFixture::ready()
        }
        .probe();
        let check = check_profile(Profile::Fetch, &no_filter);
        assert_eq!(check.level, Level::Fail);

        let no_proc = LinuxFixture {
            seccomp_status: None,
            ..LinuxFixture::ready()
        }
        .probe();
        let check = check_profile(Profile::Test, &no_proc);
        assert_eq!(check.level, Level::Fail);

        let denied_seccomp = LinuxFixture {
            seccomp_install: SyscallProbe::Denied("Invalid argument\nforged".into()),
            ..LinuxFixture::ready()
        }
        .probe();
        let denied = check_profile(Profile::Implementor, &denied_seccomp);
        assert_eq!(denied.level, Level::Fail);
        assert!(denied.detail.contains("SYS_seccomp"));
        assert!(!denied.detail.contains('\n'), "{}", denied.detail);
        assert!(denied.fix.is_some());

        // Inconclusive SYS_seccomp warns when Landlock is ready.
        let maybe_seccomp = LinuxFixture {
            seccomp_install: SyscallProbe::Inconclusive("unexpected return 0".into()),
            ..LinuxFixture::ready()
        }
        .probe();
        let warned = check_profile(Profile::Build, &maybe_seccomp);
        assert_eq!(warned.level, Level::Warn);
        assert!(warned.detail.contains("inconclusive"));
        assert!(warned.fix.is_some());

        // Multiple Linux failures are combined in one failing profile check.
        let both = LinuxFixture {
            landlock_abi: Ok(4),
            seccomp_install: SyscallProbe::Denied("Operation not permitted".into()),
            ..LinuxFixture::ready()
        }
        .probe();
        let combined = check_profile(Profile::Build, &both);
        assert_eq!(combined.level, Level::Fail);
        assert!(combined.detail.contains("Landlock ABI 4"));
        assert!(combined.detail.contains("SYS_seccomp"));
        let fix = combined.fix.as_deref().unwrap();
        assert!(fix.contains("Landlock ABI 6"), "{fix}");
        assert!(fix.contains("SYS_seccomp"), "{fix}");
    }

    #[test]
    fn check_profile_macos_and_unsupported_classify_readiness_and_confinement() {
        let ready_multi = SandboxProbe::MacOs {
            exec_path: crate::seatbelt::EXEC,
            exec_ready: true,
            confined: Ok(false),
            stack: Ok(MacOsStack::MultiUser),
        };
        let ok = check_profile(Profile::Build, &ready_multi);
        assert_eq!(ok.name, "profile");
        assert_eq!(ok.level, Level::Ok);
        assert!(ok.detail.contains("build"));
        assert!(ok.detail.contains("multi-user"));
        assert!(ok.fix.is_none());

        let ready_single = SandboxProbe::MacOs {
            exec_path: crate::seatbelt::EXEC,
            exec_ready: true,
            confined: Ok(false),
            stack: Ok(MacOsStack::SingleUser { seat_port: 9443 }),
        };
        let ok_single = check_profile(Profile::Seat, &ready_single);
        assert_eq!(ok_single.level, Level::Ok);
        assert!(ok_single.detail.contains("port=9443"));

        // Already confined macOS process fails `--profile` even though generic seatbelt warns.
        let confined = SandboxProbe::MacOs {
            exec_path: crate::seatbelt::EXEC,
            exec_ready: true,
            confined: Ok(true),
            stack: Err("unused when confined".into()),
        };
        let checks = evaluate_for_profile(
            Check::ok("settings", "defaults"),
            MethodProbe::MacOsRlimit,
            confined,
            Some(Profile::Fetch),
        );
        assert!(way::any_fail(&checks));
        let seatbelt = checks.iter().find(|c| c.name == "seatbelt").unwrap();
        assert_eq!(seatbelt.level, Level::Warn);
        let profile = checks.iter().find(|c| c.name == "profile").unwrap();
        assert_eq!(profile.level, Level::Fail);
        assert!(profile.detail.contains("nested Seatbelt"));
        assert!(profile.fix.is_some());

        // Missing sandbox-exec, confinement query failure, and stack error all fail.
        let no_exec = SandboxProbe::MacOs {
            exec_path: crate::seatbelt::EXEC,
            exec_ready: false,
            confined: Ok(false),
            stack: Ok(MacOsStack::MultiUser),
        };
        let check = check_profile(Profile::Source, &no_exec);
        assert_eq!(check.level, Level::Fail);

        let bad_query = SandboxProbe::MacOs {
            exec_path: crate::seatbelt::EXEC,
            exec_ready: true,
            confined: Err("sandbox_check failed".into()),
            stack: Ok(MacOsStack::MultiUser),
        };
        let check = check_profile(Profile::Seat, &bad_query);
        assert_eq!(check.level, Level::Fail);

        let bad_stack = SandboxProbe::MacOs {
            exec_path: crate::seatbelt::EXEC,
            exec_ready: true,
            confined: Ok(false),
            stack: Err("service HOME is missing".into()),
        };
        let stack_fail = check_profile(Profile::Build, &bad_stack);
        assert_eq!(stack_fail.level, Level::Fail);
        assert!(stack_fail.detail.contains("stack check failed"));
        assert!(stack_fail.fix.is_some());

        // Unsupported OS fails every profile with an actionable fix.
        let unsupported = evaluate_for_profile(
            Check::ok("settings", "defaults"),
            MethodProbe::OtherRlimit,
            SandboxProbe::Unsupported("freebsd"),
            Some(Profile::Source),
        );
        assert!(way::any_fail(&unsupported));
        let profile = unsupported.iter().find(|c| c.name == "profile").unwrap();
        assert_eq!(profile.level, Level::Fail);
        assert!(profile.detail.contains("freebsd"));
        assert!(profile.fix.is_some());
    }

    #[test]
    fn check_shares_reports_both_sums_side_by_side_and_classifies_disabled_and_errors() {
        const G: u64 = 1 << 30;
        let active = check_shares(&SharesProbe::Active {
            count: "size",
            running: 2,
            waiting: 1,
            size_counted: 40 * G,
            size_total: 400 * G,
            held_counted: 28 * G,
            held_charged: 18 * G,
            held_growth: 10 * G,
            held_total: 80 * G,
            available: Some(52 * G),
            reserve: 20 * G,
            available_holdback: 26 * G,
        });
        assert_eq!(active.name, "shares");
        assert_eq!(active.level, Level::Ok);
        assert!(active.fix.is_none());
        let d = &active.detail;
        for expected in [
            "count=size",
            "running=2",
            "waiting=1",
            "size=40G/400G",
            "held=28G/80G",
            "(charged=18G growth=10G)",
            "available=52G",
            "reserve=20G",
            "holdback=26G",
        ] {
            assert!(d.contains(expected), "missing {expected} in {d}");
        }

        let disabled = check_shares(&SharesProbe::Disabled {
            count: "held",
            available: Some(64 * G),
            reserve: 20 * G,
        });
        assert_eq!(disabled.level, Level::Ok);
        assert!(disabled.detail.contains("count=held"));
        assert!(disabled.detail.contains("admission=off"));
        assert!(disabled.detail.contains("available=64G"));

        let blocking_err = check_shares(&SharesProbe::Error {
            reason: "cannot read the running cap \"bad\nforged\"".into(),
            blocks_admission: true,
        });
        assert_eq!(blocking_err.level, Level::Fail);
        assert!(!blocking_err.detail.contains('\n'));
        assert!(blocking_err.fix.is_some());

        let access_err = check_shares(&SharesProbe::Error {
            reason: "permission denied".into(),
            blocks_admission: false,
        });
        assert_eq!(access_err.level, Level::Warn);
        assert!(access_err.fix.is_some());

        // Live read-only probe over lock-file shares reports both sums without removing stale files.
        let dir = tempfile::tempdir().unwrap();
        let settings = host::inspect_settings(None).expect("good defaults");
        let host_lock = host::Host::scripted_in(dir.path().to_path_buf(), settings);
        let mut share = host_lock
            .admit_ask(
                hgl_ai_kit::cap::Ask {
                    limit: 50 * G,
                    expect: Some(20 * G),
                    rank: 10,
                    time: None,
                },
                |_| panic!("waited"),
            )
            .unwrap()
            .0;
        share.holds(6 * G, 6 * G).unwrap();
        // Unlocked stale file must be ignored and left untouched by health probe.
        let stale = dir.path().join("run%2f1%2f1%2f0%2f1.lock");
        std::fs::write(&stale, b"").unwrap();

        let probed = probe_shares_in(dir.path(), &settings, Some(100 * G), Some(70 * G), false);
        assert!(stale.exists(), "health probe must stay read-only");
        let check = check_shares(&probed);
        assert_eq!(check.level, Level::Ok);
        // size sum: 40% of 50G = 20G / 400G.
        // held sum: 6G held + 14G growth = 20G / min(400G, 100-20=80G).
        assert!(
            check.detail.contains("running=1 waiting=0"),
            "{}",
            check.detail
        );
        assert!(check.detail.contains("size=20G/400G"), "{}", check.detail);
        assert!(
            check
                .detail
                .contains("held=20G/80G (charged=6G growth=14G)"),
            "{}",
            check.detail
        );
        drop(share);

        // Missing or non-directory shares_dir fails closed when unconfined, and warns only when confined.
        let missing_dir = dir.path().join("missing-shares");
        let missing_unconfined = check_shares(&probe_shares_in(
            &missing_dir,
            &settings,
            Some(100 * G),
            Some(70 * G),
            false,
        ));
        assert_eq!(missing_unconfined.level, Level::Fail);
        let missing_confined = check_shares(&probe_shares_in(
            &missing_dir,
            &settings,
            Some(100 * G),
            Some(70 * G),
            true,
        ));
        assert_eq!(missing_confined.level, Level::Warn);

        let not_a_dir = dir.path().join("regular-file");
        std::fs::write(&not_a_dir, b"").unwrap();
        let file_unconfined = check_shares(&probe_shares_in(
            &not_a_dir,
            &settings,
            Some(100 * G),
            Some(70 * G),
            false,
        ));
        assert_eq!(file_unconfined.level, Level::Fail);

        // Non-regular `.lock` entry inside shares_dir fails admission when unconfined.
        let bad_entry_dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(bad_entry_dir.path().join("bad.lock")).unwrap();
        let bad_entry = check_shares(&probe_shares_in(
            bad_entry_dir.path(),
            &settings,
            Some(100 * G),
            Some(70 * G),
            false,
        ));
        assert_eq!(bad_entry.level, Level::Fail);

        let checks = evaluate_with_shares(
            Check::ok("settings", "defaults"),
            MethodProbe::ScopeUnconfirmed,
            LinuxFixture::ready().probe(),
            probed,
            Some(Profile::Build),
        );
        assert!(checks.iter().any(|c| c.name == "shares"));
        assert!(checks.iter().any(|c| c.name == "profile"));
    }
}
