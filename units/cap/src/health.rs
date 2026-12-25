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
    /// Linux systemd user scope is reachable.
    Scope,
    /// Linux fallback to per-process `RLIMIT_AS` + sampled watchdog, with reason.
    LinuxRlimit(String),
    /// macOS native per-process `RLIMIT_AS` + sampled watchdog.
    MacOsRlimit,
    /// Other Unix fallback.
    OtherRlimit,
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
        sockets: Result<(), String>,
    },
    MacOs {
        exec_path: &'static str,
        exec_ready: bool,
        confined: Result<bool, String>,
        stack: Result<MacOsStack, String>,
    },
    Unsupported(&'static str),
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or_default()
}

/// Inspect `[cap]` host settings at `host_file`, or fall back to the default host file.
pub fn check_settings(host_file: Option<&Path>) -> Check {
    if let Some(path) = host_file {
        return match inspect(path) {
            SettingsLoad::Loaded(settings) => Check::ok(
                "settings",
                format!("{} ({})", settings.summary(), path.display()),
            ),
            SettingsLoad::Absent(settings) => Check::warn(
                "settings",
                format!(
                    "host file not found at {}; defaults active: {}",
                    path.display(),
                    settings.summary()
                ),
                "create the host file or check --host-file",
            ),
            SettingsLoad::Invalid(why) => Check::fail(
                "settings",
                first_line(&why),
                "correct [cap] in the host file",
            ),
        };
    }

    match hgl_ai_kit::settings::default_path() {
        Ok(path) => match inspect(&path) {
            SettingsLoad::Loaded(settings) => Check::ok(
                "settings",
                format!("{} ({})", settings.summary(), path.display()),
            ),
            SettingsLoad::Absent(settings) => Check::ok(
                "settings",
                format!(
                    "defaults (no host file at {}); {}",
                    path.display(),
                    settings.summary()
                ),
            ),
            SettingsLoad::Invalid(why) => Check::fail(
                "settings",
                first_line(&why),
                "correct [cap] in the host file",
            ),
        },
        Err(err) => Check::warn(
            "settings",
            format!(
                "cannot resolve default host file ({err}); defaults active: {}",
                CapSettings::default().summary()
            ),
            "set HGL_AI_HOST_FILE, XDG_CONFIG_HOME or HOME, or pass --host-file",
        ),
    }
}

fn check_method(probe: &MethodProbe) -> Check {
    match probe {
        MethodProbe::Scope => Check::ok(
            "method",
            "scope (user systemd bus reachable, systemd-run on PATH)",
        ),
        MethodProbe::LinuxRlimit(why) => Check::warn(
            "method",
            format!("rlimit ({why})"),
            "start user systemd and ensure systemd-run is on PATH for scope limits",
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
            sockets,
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
                match seccomp_status {
                    Some((mode, Some(filters))) => Check::ok(
                        "seccomp",
                        format!("supported ({arch}, mode={mode}, filters={filters})"),
                    ),
                    Some((mode, None)) => Check::fail(
                        "seccomp",
                        format!("CONFIG_SECCOMP_FILTER unavailable ({arch}, mode={mode})"),
                        "enable CONFIG_SECCOMP_FILTER in the kernel",
                    ),
                    None => Check::fail(
                        "seccomp",
                        format!("unavailable in /proc/self/status ({arch})"),
                        "enable CONFIG_SECCOMP and CONFIG_SECCOMP_FILTER in the kernel",
                    ),
                }
            };

            let sockets = match sockets {
                Ok(()) => Check::ok("sockets", "--sockets supported (PIDFD_THREAD available)"),
                Err(why) => Check::warn(
                    "sockets",
                    format!("--sockets unavailable: {why}"),
                    "upgrade to Linux 6.9 or later for --sockets",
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
fn probe_method() -> MethodProbe {
    use std::os::unix::fs::FileTypeExt as _;
    use std::os::unix::net::{UnixDatagram, UnixStream};

    if crate::find_on_path("systemd-run").is_none() {
        return MethodProbe::LinuxRlimit("systemd-run not found on PATH".into());
    }
    if UnixDatagram::unbound().is_err() {
        return MethodProbe::LinuxRlimit("Unix sockets restricted (sandboxed)".into());
    }
    let bus = crate::runtime_dir().join("bus");
    if !std::fs::metadata(&bus).is_ok_and(|m| m.file_type().is_socket()) {
        return MethodProbe::LinuxRlimit(format!(
            "user systemd bus socket not found at {}",
            bus.display()
        ));
    }
    if let Err(err) = UnixStream::connect(&bus) {
        return MethodProbe::LinuxRlimit(format!("user systemd bus not reachable: {err}"));
    }
    MethodProbe::Scope
}

#[cfg(target_os = "macos")]
fn probe_method() -> MethodProbe {
    MethodProbe::MacOsRlimit
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn probe_method() -> MethodProbe {
    MethodProbe::OtherRlimit
}

#[cfg(target_os = "linux")]
fn probe_sandbox() -> SandboxProbe {
    let landlock_abi = crate::sandbox::landlock_abi().map_err(|e| e.to_string());
    let seccomp_arch = crate::sandbox::seccomp_arch_supported();
    let seccomp_status = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|text| parse_proc_seccomp(&text));
    let sockets = crate::sandbox::sockets_supported().map_err(|e| e.to_string());
    SandboxProbe::Linux {
        arch: std::env::consts::ARCH,
        landlock_abi,
        seccomp_arch,
        seccomp_status,
        sockets,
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
    let mut checks = vec![settings, check_method(&method)];
    checks.extend(check_sandbox(&sandbox));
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
        out.push_str(&check.line());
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
            MethodProbe::Scope,
            SandboxProbe::Linux {
                arch: "x86_64",
                landlock_abi: Ok(6),
                seccomp_arch: true,
                seccomp_status: Some((2, Some(1))),
                sockets: Ok(()),
            },
        );
        assert!(!way::any_fail(&ok));
        assert!(ok.iter().all(|c| c.level == Level::Ok), "{ok:?}");

        let degraded = evaluate(
            Check::ok("settings", "defaults"),
            MethodProbe::LinuxRlimit("systemd-run not found on PATH".into()),
            SandboxProbe::Linux {
                arch: "x86_64",
                landlock_abi: Ok(5),
                seccomp_arch: true,
                seccomp_status: Some((0, None)),
                sockets: Err("--sockets needs Linux 6.9 or later".into()),
            },
        );
        assert!(way::any_fail(&degraded));
        let by_name = |name: &str| degraded.iter().find(|c| c.name == name).unwrap();
        assert_eq!(by_name("method").level, Level::Warn);
        assert_eq!(by_name("landlock").level, Level::Fail);
        assert_eq!(by_name("seccomp").level, Level::Fail);
        assert_eq!(by_name("sockets").level, Level::Warn);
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
