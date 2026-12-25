//! Diagnostic health checks (`hgl-ai cap health [--json]`, `health.v1`).
//!
//! Reports active `[cap]` host settings, detected enforcement method, and platform
//! sandbox readiness without spawning any external commands.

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

/// Evaluate health checks from supplied probe inputs without touching OS state.
pub fn evaluate(settings: Check, method: MethodProbe, sandbox: SandboxProbe) -> Vec<Check> {
    let mut checks = vec![sanitize_check(settings)];
    checks.push(sanitize_check(check_method(&method)));
    checks.extend(check_sandbox(&sandbox).into_iter().map(sanitize_check));
    checks
}

/// Collect live health checks without spawning external commands.
pub fn collect(host_file: Option<&Path>) -> Vec<Check> {
    evaluate(check_settings(host_file), probe_method(), probe_sandbox())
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
        assert!(d.contains("total_gib=400"), "{d}");
        assert!(d.contains("socket_calls=128"), "{d}");
        assert!(d.contains("census_limit=1m"), "{d}");
        assert!(d.contains("census_retries=8"), "{d}");
        assert!(missing.fix.is_some());

        // Valid [cap] table passes and reflects all configured values.
        std::fs::write(
            &file,
            "[cap]\n\
             total_gib = 300\n\
             count_percent = 50\n\
             reserve_gib = 16\n\
             start_percent = 20\n\
             block_for = \"120s\"\n\
             recheck = \"3s\"\n\
             report_every = \"2m\"\n\
             slice_wait = \"5s\"\n\
             socket_calls = 64\n\
             census_limit = \"0\"\n\
             census_retries = 4\n",
        )
        .unwrap();
        let valid = check_settings(Some(&file));
        assert_eq!(valid.level, Level::Ok);
        assert!(valid.fix.is_none());
        let d = &valid.detail;
        for expected in [
            "total_gib=300",
            "count_percent=50",
            "reserve_gib=16",
            "start_percent=20",
            "block_for=2m",
            "recheck=3s",
            "report_every=2m",
            "slice_wait=5s",
            "socket_calls=64",
            "census_limit=0",
            "census_retries=4",
        ] {
            assert!(d.contains(expected), "missing {expected} in {d}");
        }

        // Invalid [cap] values fail without leaking raw secret-like values.
        for (bad, forbidden) in [
            ("total_gib = 0", ""),
            ("count_percent = 101", "101"),
            ("start_percent = 101", "101"),
            ("block_for = \"secret-bad\"", "secret-bad"),
            ("recheck = \"0s\"", "0s"),
            ("report_every = \"0\"", ""),
            ("slice_wait = \"9x\"", "9x"),
            ("socket_calls = 0", ""),
            ("census_limit = \"secret-census\"", "secret-census"),
            ("census_retries = -1", ""),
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
}
