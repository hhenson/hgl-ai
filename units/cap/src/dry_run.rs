//! Non-destructive inspection of `hgl-ai cap --dry-run [--json]`.
//!
//! Validates flags, limits, and sandbox profile/path combinations using the same rules as
//! a real run, and resolves the effective method, admission mode, sandbox plan, and command
//! argv without acquiring admission locks or spawning any child process.

pub use crate::sandbox::UnixString;
use crate::{
    CapSpec, Method, SoftLimits, format_duration, format_size,
    health::{self, MethodProbe},
    sandbox::{self, Profile, SandboxPlan},
};
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

/// Caller-supplied sandbox flags to validate and resolve.
pub struct SandboxInput<'a> {
    pub profile: Option<Profile>,
    pub writable: &'a [PathBuf],
    pub readable: &'a [PathBuf],
    pub grant_read: &'a [PathBuf],
    pub sockets: Option<&'a Path>,
    pub terminal: bool,
}

/// Resolved soft warning thresholds.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SoftLimitsPlan {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time: Option<String>,
}

/// Resolved hard and soft resource limits.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct LimitsPlan {
    pub mem_bytes: u64,
    pub mem: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time: Option<String>,
    pub kill_after_secs: u64,
    pub kill_after: String,
    /// Whether per-process `RLIMIT_AS` applies under the resolved method.
    /// Always `false` for `Method::Scope`, which enforces cgroup `MemoryMax`.
    pub address_limit: bool,
    /// Configured `RLIMIT_AS` setting used if `Method::Rlimit` is active or fallen back to.
    pub rlimit_address_limit: bool,
    pub soft: SoftLimitsPlan,
}

/// Non-destructive admission plan. Never acquires admission locks or holds a share;
/// on Linux under seccomp filtering, `host::confined()` briefly probes an
/// ephemeral abstract socket name to detect whether named Unix sockets are blocked.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct AdmissionPlan {
    pub mode: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub counted_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub needed_available_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Resolved target command executable and argv.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CommandPlan {
    pub executable: UnixString,
    pub argv: Vec<UnixString>,
}

/// Complete resolved dry-run plan for `hgl-ai cap --dry-run`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DryRunPlan {
    pub dry_run: bool,
    pub method: Method,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub method_detail: Option<String>,
    pub limits: LimitsPlan,
    pub admission: AdmissionPlan,
    pub sandbox: Option<SandboxPlan>,
    pub command: CommandPlan,
}

/// Map a non-spawning [`MethodProbe`] to the effective [`Method`] and explanation.
pub fn method_from_probe(probe: &MethodProbe) -> (Method, String) {
    match probe {
        MethodProbe::ScopeUnconfirmed => (
            Method::Scope,
            "unconfirmed: executable systemd-run and user bus reachable; no launch probe".into(),
        ),
        MethodProbe::LinuxBusBusy => (
            Method::Scope,
            "unconfirmed: user systemd bus busy on nonblocking probe".into(),
        ),
        MethodProbe::LinuxRlimit(why) => (Method::Rlimit, why.clone()),
        MethodProbe::MacOsRlimit => (
            Method::Rlimit,
            "macos: per-process address-space limit and sampled watchdog".into(),
        ),
        MethodProbe::OtherRlimit => (
            Method::Rlimit,
            "per-process address-space limit and sampled watchdog".into(),
        ),
    }
}

fn admission_from_inputs(
    mem_bytes: u64,
    expect: Option<u64>,
    host_file: Option<&Path>,
    nested: io::Result<crate::host::PreviewNested>,
    host_ram: Option<u64>,
) -> AdmissionPlan {
    use crate::host::{self, Count, PreviewNested};

    let (settings, settings_note) = match host::inspect_settings(host_file) {
        Ok(s) => (s, None),
        Err(why) => (
            host::inspect_settings(None).expect("good defaults"),
            Some(format!(
                "invalid host admission settings ({why}); defaults apply"
            )),
        ),
    };
    let (counted, total, needed, fit_note) = match settings.count {
        Count::Size => {
            let counted = settings.counted(mem_bytes);
            let total = settings.total;
            let needed = settings.needs(mem_bytes);
            let fit_note = if counted > total {
                let (c, t) = (format_size(counted), format_size(total));
                Some(format!("exceeds host cap total ({c} > {t})"))
            } else if host_ram.is_some_and(|ram| needed > ram) {
                let needed_str = format_size(needed);
                Some(format!(
                    "needs {needed_str} available, which exceeds host RAM"
                ))
            } else {
                settings_note
            };
            (counted, total, needed, fit_note)
        }
        Count::Held => {
            let expected = expect
                .map(|e| e.min(mem_bytes))
                .unwrap_or_else(|| settings.counted(mem_bytes));
            let total = host_ram.map_or(settings.total, |ram| settings.effective_total(ram));
            let needed = settings.reserve.saturating_add(expected);
            let fit_note = if expected > total {
                let (c, t) = (host::tenths(expected, true), host::tenths(total, false));
                Some(format!("expectation exceeds host cap total ({c} > {t})"))
            } else {
                settings_note
            };
            (expected, total, needed, fit_note)
        }
    };
    match nested {
        Ok(PreviewNested::Inside) => AdmissionPlan {
            mode: "inside",
            counted_bytes: None,
            total_bytes: None,
            needed_available_bytes: None,
            detail: Some("would join outer cap share".into()),
        },
        Ok(PreviewNested::Loose) => AdmissionPlan {
            mode: "loose",
            counted_bytes: Some(counted),
            total_bytes: Some(total),
            needed_available_bytes: Some(needed),
            detail: Some(match fit_note {
                Some(note) => {
                    format!("inside an unsliced outer cap (immediate check, no waiting): {note}")
                }
                None => concat!(
                    "inside an unsliced outer cap; checks host room immediately ",
                    "without waiting and refuses if unavailable"
                )
                .into(),
            }),
        },
        Ok(PreviewNested::Outside) => AdmissionPlan {
            mode: "share",
            counted_bytes: Some(counted),
            total_bytes: Some(total),
            needed_available_bytes: Some(needed),
            detail: fit_note,
        },
        Err(e) => AdmissionPlan {
            mode: "share",
            counted_bytes: Some(counted),
            total_bytes: Some(total),
            needed_available_bytes: Some(needed),
            detail: Some(format!("could not read active caps: {e}")),
        },
    }
}

#[cfg(target_os = "linux")]
fn inspect_admission(mem_bytes: u64, expect: Option<u64>) -> AdmissionPlan {
    use crate::host;

    if std::env::var_os(crate::POOLED_ENV).is_some() {
        return AdmissionPlan {
            mode: "exempt",
            counted_bytes: None,
            total_bytes: None,
            needed_available_bytes: None,
            detail: Some("HGL_AI_STEP_POOLED is set; no host share needed".into()),
        };
    }
    if host::confined() {
        return match host::in_sandbox() {
            Ok(()) => AdmissionPlan {
                mode: "inside-sandbox",
                counted_bytes: None,
                total_bytes: None,
                needed_available_bytes: None,
                detail: Some("inside an admitted outer cap's slice".into()),
            },
            Err(e) => AdmissionPlan {
                mode: "sandbox-refused",
                counted_bytes: None,
                total_bytes: None,
                needed_available_bytes: None,
                detail: Some(e.to_string()),
            },
        };
    }
    let share = std::env::var(crate::SHARE_ENV).ok();
    let slice = std::env::var(crate::SLICE_ENV).ok();
    let file = hgl_ai_kit::settings::default_path().ok();
    let nested = host::preview_nested(share.as_deref(), slice.as_deref());
    let ram = host::host_ram().ok();
    admission_from_inputs(mem_bytes, expect, file.as_deref(), nested, ram)
}

#[cfg(target_os = "macos")]
fn inspect_admission(mem_bytes: u64, expect: Option<u64>) -> AdmissionPlan {
    use crate::host::{self, MacOsDecision};

    if std::env::var_os(crate::POOLED_ENV).is_some() {
        return AdmissionPlan {
            mode: "exempt",
            counted_bytes: None,
            total_bytes: None,
            needed_available_bytes: None,
            detail: Some("HGL_AI_STEP_POOLED is set; no host share needed".into()),
        };
    }
    let file = hgl_ai_kit::settings::default_path().ok();
    let share = std::env::var(crate::SHARE_ENV).ok();
    let dir = match host::macos_decision(
        false,
        host::shares_dir(file.as_deref()),
        host::confined(),
        host::confined_in,
        host::sandbox_admission(),
        share.as_deref(),
    ) {
        MacOsDecision::Pooled => {
            return AdmissionPlan {
                mode: "exempt",
                counted_bytes: None,
                total_bytes: None,
                needed_available_bytes: None,
                detail: Some("HGL_AI_STEP_POOLED is set; no host share needed".into()),
            };
        }
        MacOsDecision::Unset => {
            return AdmissionPlan {
                mode: "none",
                counted_bytes: None,
                total_bytes: None,
                needed_available_bytes: None,
                detail: Some("cap.shares_dir is not set".into()),
            };
        }
        MacOsDecision::InsideSandbox => {
            return AdmissionPlan {
                mode: "inside-sandbox",
                counted_bytes: None,
                total_bytes: None,
                needed_available_bytes: None,
                detail: Some("inside an admitted outer cap's sandbox".into()),
            };
        }
        MacOsDecision::SandboxRefused(why) => {
            return AdmissionPlan {
                mode: "sandbox-refused",
                counted_bytes: None,
                total_bytes: None,
                needed_available_bytes: None,
                detail: Some(why),
            };
        }
        MacOsDecision::Invalid(why) => {
            return AdmissionPlan {
                mode: "share",
                counted_bytes: None,
                total_bytes: None,
                needed_available_bytes: None,
                detail: Some(format!("invalid cap.shares_dir: {why}")),
            };
        }
        MacOsDecision::Active(dir) => dir,
    };
    let nested = host::preview_nested_in(&dir, share.as_deref(), None);
    let ram = host::host_ram().ok();
    admission_from_inputs(mem_bytes, expect, file.as_deref(), nested, ram)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn inspect_admission(_mem_bytes: u64, _expect: Option<u64>) -> AdmissionPlan {
    AdmissionPlan {
        mode: "none",
        counted_bytes: None,
        total_bytes: None,
        needed_available_bytes: None,
        detail: Some("host-wide admission is not available on this platform".into()),
    }
}

/// Validate flags and sandbox options and inspect live method and admission without
/// acquiring admission locks or spawning any child process.
pub fn inspect(
    spec: &CapSpec,
    expect: Option<u64>,
    soft: &SoftLimits,
    sandbox: SandboxInput<'_>,
    executable: &Path,
    argv: &[OsString],
) -> io::Result<DryRunPlan> {
    let args = argv.get(1..).unwrap_or(&[]);
    let sandbox_plan = sandbox::plan(
        sandbox.profile,
        sandbox.writable,
        sandbox.readable,
        sandbox.grant_read,
        sandbox.sockets,
        sandbox.terminal,
        executable,
        args,
    )?;
    let (method, method_detail) = method_from_probe(&health::probe_method());
    let admission = inspect_admission(spec.mem_bytes, expect);
    Ok(DryRunPlan::build(
        method,
        Some(method_detail),
        spec,
        soft,
        admission,
        sandbox_plan,
        executable,
        argv,
    ))
}

impl DryRunPlan {
    /// Construct a [`DryRunPlan`] from pre-resolved inputs without touching live OS state.
    #[allow(clippy::too_many_arguments)]
    pub fn build(
        method: Method,
        method_detail: Option<String>,
        spec: &CapSpec,
        soft: &SoftLimits,
        admission: AdmissionPlan,
        sandbox: Option<SandboxPlan>,
        executable: &Path,
        argv: &[OsString],
    ) -> Self {
        let soft_plan = SoftLimitsPlan {
            memory_bytes: soft.memory.as_ref().map(|(bytes, _)| *bytes),
            memory: soft.memory.as_ref().map(|(_, text)| text.clone()),
            time_secs: soft.time.as_ref().map(|(dur, _)| dur.as_secs()),
            time: soft.time.as_ref().map(|(_, text)| text.clone()),
        };
        let limits = LimitsPlan {
            mem_bytes: spec.mem_bytes,
            mem: format_size(spec.mem_bytes),
            time_secs: spec.time.map(|d| d.as_secs()),
            time: spec.time.map(format_duration),
            kill_after_secs: spec.kill_after.as_secs(),
            kill_after: format_duration(spec.kill_after),
            address_limit: method == Method::Rlimit && spec.address_limit,
            rlimit_address_limit: spec.address_limit,
            soft: soft_plan,
        };
        let command = CommandPlan {
            executable: UnixString::from_path(executable),
            argv: argv
                .iter()
                .map(|arg| UnixString::from_os_str(arg.as_os_str()))
                .collect(),
        };
        Self {
            dry_run: true,
            method,
            method_detail,
            limits,
            admission,
            sandbox,
            command,
        }
    }

    /// Serialize the plan as compact JSON.
    pub fn to_json(&self) -> io::Result<String> {
        serde_json::to_string(self).map_err(io::Error::other)
    }

    /// Render the resolved plan as concise human-readable lines.
    pub fn format_human(&self) -> String {
        let method_line = match &self.method_detail {
            Some(detail) => format!(
                "method: {} ({})",
                method_name(self.method),
                health::sanitize(detail)
            ),
            None => format!("method: {}", method_name(self.method)),
        };
        let flag = self.limits.rlimit_address_limit;
        let rlimit_addr = if flag { "on" } else { "off" };
        let mem_line = match self.method {
            Method::Scope => format!(
                "memory: {} ({} bytes, address-limit: n/a for scope; rlimit fallback: {rlimit_addr})",
                self.limits.mem, self.limits.mem_bytes
            ),
            Method::Rlimit => format!(
                "memory: {} ({} bytes, address-limit: {rlimit_addr})",
                self.limits.mem, self.limits.mem_bytes
            ),
        };
        let mut lines = vec![
            "dry-run: hgl-ai cap (no process spawned, no admission lock acquired)".to_owned(),
            method_line,
            mem_line,
            format!(
                "time: {} (kill-after: {})",
                self.limits.time.as_deref().unwrap_or("none"),
                self.limits.kill_after
            ),
            format!("soft: {}", format_soft(&self.limits.soft)),
            format!("admission: {}", format_admission(&self.admission)),
        ];
        match &self.sandbox {
            None => lines.push("sandbox: none".to_owned()),
            Some(sb) => {
                let term = if sb.terminal && !sb.terminal_flag {
                    "true (profile default)".to_owned()
                } else {
                    sb.terminal.to_string()
                };
                lines.push(format!(
                    "sandbox: profile={} role={} network={} terminal={term}",
                    sb.profile.name(),
                    sb.role,
                    sb.network
                ));
                lines.push(format!("  writable: {}", format_paths(&sb.writable)));
                lines.push(format!("  readable: {}", format_paths(&sb.readable)));
                if !sb.grant_read.is_empty() {
                    lines.push(format!("  grant-read: {}", format_paths(&sb.grant_read)));
                }
                let sockets = sb
                    .sockets
                    .as_ref()
                    .map_or_else(|| "none".to_owned(), UnixString::format_path);
                lines.push(format!("  sockets: {sockets}"));
                if let Some(host_file) = &sb.host_file {
                    lines.push(format!("  host-file: {}", host_file.format_path()));
                }
                if !sb.extra_read.is_empty() {
                    lines.push(format!("  extra-read: {}", format_paths(&sb.extra_read)));
                }
                if !sb.git_worktrees.is_empty() {
                    let trees = format_paths(&sb.git_worktrees);
                    lines.push(format!("  git-worktrees: {trees}"));
                }
            }
        }
        let argv = &self.command.argv;
        let argv: Vec<String> = argv.iter().map(UnixString::format_arg).collect();
        let exe = self.command.executable.format_path();
        lines.push(format!("command: {exe} [{}]", argv.join(", ")));
        lines.join("\n")
    }
}

fn method_name(method: Method) -> &'static str {
    match method {
        Method::Scope => "scope",
        Method::Rlimit => "rlimit",
    }
}

fn format_soft(soft: &SoftLimitsPlan) -> String {
    let mut parts = Vec::new();
    if let Some(mem) = &soft.memory {
        parts.push(format!("memory={}", health::sanitize(mem)));
    }
    if let Some(time) = &soft.time {
        parts.push(format!("time={}", health::sanitize(time)));
    }
    if parts.is_empty() {
        "none".to_owned()
    } else {
        parts.join(", ")
    }
}

fn format_admission(admission: &AdmissionPlan) -> String {
    let mut notes = Vec::new();
    if let (Some(counted), Some(total), Some(needed)) = (
        admission.counted_bytes,
        admission.total_bytes,
        admission.needed_available_bytes,
    ) {
        notes.push(format!(
            "counted {} of {}, needs {} available",
            format_size(counted),
            format_size(total),
            format_size(needed)
        ));
    }
    if let Some(detail) = &admission.detail {
        notes.push(health::sanitize(detail));
    }
    if notes.is_empty() {
        admission.mode.to_owned()
    } else {
        format!("{} ({})", admission.mode, notes.join("; "))
    }
}

fn format_paths(paths: &[UnixString]) -> String {
    if paths.is_empty() {
        "none".to_owned()
    } else {
        paths
            .iter()
            .map(UnixString::format_path)
            .collect::<Vec<_>>()
            .join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::seatbelt::Role;
    use serde_json::Value;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;
    use std::time::Duration;

    fn sample_admission() -> AdmissionPlan {
        AdmissionPlan {
            mode: "share",
            counted_bytes: Some(400 << 20),
            total_bytes: Some(400 << 30),
            needed_available_bytes: Some(21 << 30),
            detail: None,
        }
    }

    #[test]
    fn unsandboxed_plan_renders_human_and_json_for_rlimit_and_scope() {
        let spec = CapSpec::new(2 << 30)
            .with_time(Duration::from_secs(90))
            .with_kill_after(Duration::from_secs(15))
            .with_address_limit(false);
        let soft = SoftLimits {
            memory: Some((1 << 30, "1G".into())),
            time: Some((Duration::from_secs(60), "1m".into())),
        };
        let argv = ["sh", "-c", "true"].map(OsString::from);
        let plan = DryRunPlan::build(
            Method::Rlimit,
            Some("test rlimit".into()),
            &spec,
            &soft,
            sample_admission(),
            None,
            Path::new("/bin/sh"),
            &argv,
        );

        let human = plan.format_human();
        assert!(human.contains("dry-run: hgl-ai cap"), "{human}");
        assert!(human.contains("method: rlimit (test rlimit)"), "{human}");
        assert!(
            human.contains("memory: 2G (2147483648 bytes, address-limit: off)"),
            "{human}"
        );
        assert!(human.contains("time: 90s (kill-after: 15s)"), "{human}");
        assert!(human.contains("soft: memory=1G, time=1m"), "{human}");
        assert!(human.contains("sandbox: none"), "{human}");
        assert!(
            human.contains(r#"command: "/bin/sh" ["sh", "-c", "true"]"#),
            "{human}"
        );

        let val: Value = serde_json::from_str(&plan.to_json().unwrap()).unwrap();
        assert_eq!(val["dry_run"], true);
        assert_eq!(val["method"], "rlimit");
        assert_eq!(val["limits"]["mem_bytes"], 2u64 << 30);
        assert_eq!(val["limits"]["mem"], "2G");
        assert_eq!(val["limits"]["time_secs"], 90);
        assert_eq!(val["limits"]["kill_after_secs"], 15);
        assert_eq!(val["limits"]["address_limit"], false);
        assert_eq!(val["limits"]["rlimit_address_limit"], false);
        assert_eq!(val["limits"]["soft"]["memory_bytes"], 1u64 << 30);
        assert_eq!(val["limits"]["soft"]["memory"], "1G");
        assert_eq!(val["limits"]["soft"]["time_secs"], 60);
        assert_eq!(val["limits"]["soft"]["time"], "1m");
        assert_eq!(val["admission"]["mode"], "share");
        assert!(val["sandbox"].is_null());
        assert_eq!(val["command"]["executable"], "/bin/sh");
        assert_eq!(
            val["command"]["argv"],
            serde_json::json!(["sh", "-c", "true"])
        );

        // Scope does not apply RLIMIT_AS; it reports address_limit=false and fallback setting.
        let scope_spec = CapSpec::new(1 << 30);
        let scope_plan = DryRunPlan::build(
            Method::Scope,
            None,
            &scope_spec,
            &SoftLimits::default(),
            sample_admission(),
            None,
            Path::new("/bin/sh"),
            &argv,
        );
        let scope_human = scope_plan.format_human();
        assert!(
            scope_human.contains("address-limit: n/a for scope; rlimit fallback: on"),
            "{scope_human}"
        );
        let scope_val: Value = serde_json::from_str(&scope_plan.to_json().unwrap()).unwrap();
        assert_eq!(scope_val["limits"]["address_limit"], false);
        assert_eq!(scope_val["limits"]["rlimit_address_limit"], true);
    }

    #[test]
    fn sandbox_plan_resolves_paths_and_implicit_seat_profile() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let work = root.join("work");
        let src = root.join("src");
        let sock = work.join("sock");
        let scratch_parent = root.join("tmp");
        for path in [&work, &src, &sock, &scratch_parent] {
            std::fs::create_dir_all(path).unwrap();
        }
        let program = Path::new("/bin/sh");

        // No sandbox flags -> unsandboxed, even if scratch_parent does not exist.
        let missing = root.join("no-such-tmp");
        let none = sandbox::plan_with(
            None,
            &[],
            &[],
            &[],
            None,
            false,
            program,
            &[],
            Some(&missing),
            false,
        )
        .unwrap();
        assert!(none.is_none());

        // Directories or --terminal alone select `seat`.
        let implicit = sandbox::plan_with(
            None,
            std::slice::from_ref(&work),
            std::slice::from_ref(&src),
            &[],
            None,
            true,
            program,
            &[],
            Some(&scratch_parent),
            false,
        )
        .unwrap()
        .unwrap();
        assert_eq!(implicit.profile, Profile::Seat);
        assert_eq!(implicit.role, "seat");
        assert_eq!(implicit.writable, vec![UnixString::from_path(&work)]);
        assert_eq!(implicit.readable, vec![UnixString::from_path(&src)]);
        assert!(implicit.grant_read.is_empty());
        assert_eq!(implicit.sockets, None);
        assert!(implicit.terminal_flag);
        assert!(implicit.terminal);

        // --grant-read alone selects `seat`, skips missing files, and records present ones.
        let token = root.join("token.json");
        std::fs::write(&token, "secret").unwrap();
        let absent = root.join("missing.json");
        let grant_only = sandbox::plan_with(
            None,
            &[],
            &[],
            &[token.clone(), absent.clone()],
            None,
            false,
            program,
            &[],
            Some(&scratch_parent),
            false,
        )
        .unwrap()
        .unwrap();
        assert_eq!(grant_only.profile, Profile::Seat);
        assert_eq!(grant_only.grant_read, vec![UnixString::from_path(&token)]);
        let missing_only = sandbox::plan_with(
            None,
            &[],
            &[],
            std::slice::from_ref(&absent),
            None,
            false,
            program,
            &[],
            Some(&scratch_parent),
            false,
        )
        .unwrap()
        .unwrap();
        assert_eq!(missing_only.profile, Profile::Seat);
        assert!(missing_only.grant_read.is_empty());

        // Explicit build profile with readable source and writable build subdir inside it.
        let build_dir = src.join("build");
        std::fs::create_dir(&build_dir).unwrap();
        #[cfg(target_os = "linux")]
        let sockets_arg = Some(sock.as_path());
        #[cfg(not(target_os = "linux"))]
        let sockets_arg: Option<&Path> = None;
        let build_plan = sandbox::plan_with(
            Some(Profile::Build),
            &[work.clone(), build_dir.clone()],
            std::slice::from_ref(&src),
            std::slice::from_ref(&token),
            sockets_arg,
            false,
            program,
            &[],
            Some(&scratch_parent),
            false,
        )
        .unwrap()
        .unwrap();
        assert_eq!(build_plan.profile, Profile::Build);
        assert_eq!(build_plan.role, "builder-step");
        assert_eq!(build_plan.writable.len(), 2);
        assert_eq!(build_plan.readable, vec![UnixString::from_path(&src)]);
        assert_eq!(build_plan.grant_read, vec![UnixString::from_path(&token)]);
        assert!(!build_plan.terminal_flag);
        assert_eq!(build_plan.terminal, cfg!(target_os = "macos"));
        #[cfg(target_os = "linux")]
        assert_eq!(build_plan.sockets, Some(UnixString::from_path(&sock)));
        #[cfg(not(target_os = "linux"))]
        assert_eq!(build_plan.sockets, None);

        let full = DryRunPlan::build(
            Method::Scope,
            None,
            &CapSpec::new(1 << 30),
            &SoftLimits::default(),
            sample_admission(),
            Some(build_plan),
            program,
            &[OsString::from("sh")],
        );
        let human = full.format_human();
        let work_str = work.to_string_lossy();
        let src_str = src.to_string_lossy();
        let token_str = token.to_string_lossy();
        assert!(
            human.contains("sandbox: profile=build role=builder-step"),
            "{human}"
        );
        assert!(human.contains(work_str.as_ref()), "{human}");
        assert!(human.contains(src_str.as_ref()), "{human}");
        assert!(human.contains("  grant-read: "), "{human}");
        assert!(human.contains(token_str.as_ref()), "{human}");
        let json: Value = serde_json::from_str(&full.to_json().unwrap()).unwrap();
        assert_eq!(json["method"], "scope");
        assert_eq!(json["sandbox"]["profile"], "build");
        assert_eq!(json["sandbox"]["role"], "builder-step");
        assert_eq!(
            json["sandbox"]["grant_read"],
            serde_json::json!([token_str.as_ref()])
        );
        assert_eq!(json["sandbox"]["terminal_flag"], false);
        assert_eq!(json["sandbox"]["terminal"], cfg!(target_os = "macos"));
    }

    #[test]
    fn sandbox_plan_refuses_invalid_profile_and_path_and_scratch_combinations() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let work = root.join("work");
        let inside = work.join("inside");
        let outside = root.join("outside");
        let scratch_parent = root.join("tmp");
        let link = root.join("link");
        for path in [&inside, &outside, &scratch_parent] {
            std::fs::create_dir_all(path).unwrap();
        }
        std::os::unix::fs::symlink(&work, &link).unwrap();
        let program = Path::new("/bin/sh");

        // --terminal refused for fetch and source.
        let fetch_term = sandbox::plan_with(
            Some(Profile::Fetch),
            &[],
            &[],
            &[],
            None,
            true,
            program,
            &[],
            Some(&scratch_parent),
            false,
        );
        let err = fetch_term.unwrap_err().to_string();
        assert!(err.contains("fetch profile has no terminals"), "{err}");
        let source_term = sandbox::plan_with(
            Some(Profile::Source),
            &[],
            &[],
            &[],
            None,
            true,
            program,
            &[],
            Some(&scratch_parent),
            false,
        );
        let err = source_term.unwrap_err().to_string();
        assert!(err.contains("source profile has no terminals"), "{err}");

        // --readable inside --writable is refused.
        let nested_read = sandbox::plan_with(
            Some(Profile::Build),
            std::slice::from_ref(&work),
            std::slice::from_ref(&inside),
            &[],
            None,
            false,
            program,
            &[],
            Some(&scratch_parent),
            false,
        );
        let err = nested_read.unwrap_err().to_string();
        assert!(
            err.contains("readable directory is inside a writable one"),
            "{err}"
        );

        // --grant-read inside --writable or relative is refused.
        let inside_file = work.join("key");
        std::fs::write(&inside_file, "secret").unwrap();
        let nested_grant = sandbox::plan_with(
            Some(Profile::Seat),
            std::slice::from_ref(&work),
            &[],
            std::slice::from_ref(&inside_file),
            None,
            false,
            program,
            &[],
            Some(&scratch_parent),
            false,
        );
        assert_eq!(
            nested_grant.unwrap_err().to_string(),
            "a granted file is inside a writable one"
        );
        let rel_grant = sandbox::plan_with(
            Some(Profile::Seat),
            &[],
            &[],
            &[PathBuf::from("relative/key")],
            None,
            false,
            program,
            &[],
            Some(&scratch_parent),
            false,
        );
        assert!(rel_grant.is_err());

        // fetch refuses any writable overlap with a readable checkout.
        let fetch_overlap = sandbox::plan_with(
            Some(Profile::Fetch),
            std::slice::from_ref(&inside),
            std::slice::from_ref(&work),
            &[],
            None,
            false,
            program,
            &[],
            Some(&scratch_parent),
            false,
        );
        let err = fetch_overlap.unwrap_err().to_string();
        assert!(err.contains("fetch writes overlap the checkout"), "{err}");

        // fetch refuses TMPDIR/scratch parent inside a readable checkout without creating dirs.
        let scratch_overlap = sandbox::plan_with(
            Some(Profile::Fetch),
            &[],
            std::slice::from_ref(&work),
            &[],
            None,
            false,
            program,
            &[],
            Some(&inside),
            false,
        );
        let err = scratch_overlap.unwrap_err().to_string();
        assert!(err.contains("fetch writes overlap the checkout"), "{err}");
        let entries = std::fs::read_dir(&inside).unwrap().count();
        assert_eq!(entries, 0, "dry-run must not create scratch directories");

        // Symlinked grant directories are refused.
        assert!(
            sandbox::plan_with(
                Some(Profile::Seat),
                std::slice::from_ref(&link),
                &[],
                &[],
                None,
                false,
                program,
                &[],
                Some(&scratch_parent),
                false,
            )
            .is_err()
        );

        // --sockets outside writable (Linux) or refused on non-Linux; source always refuses it.
        assert!(
            sandbox::plan_with(
                Some(Profile::Seat),
                std::slice::from_ref(&work),
                &[],
                &[],
                Some(&outside),
                false,
                program,
                &[],
                Some(&scratch_parent),
                false,
            )
            .is_err()
        );
        assert!(
            sandbox::plan_with(
                Some(Profile::Source),
                std::slice::from_ref(&work),
                &[],
                &[],
                Some(&inside),
                false,
                program,
                &[],
                Some(&scratch_parent),
                false,
            )
            .is_err()
        );
    }

    #[test]
    fn effective_terminal_and_macos_fetch_utf8_preflight_match_runtime() {
        assert!(!sandbox::effective_terminal(Role::Seat, false, false));
        assert!(sandbox::effective_terminal(Role::Seat, true, false));
        assert!(sandbox::effective_terminal(Role::Seat, false, true));
        assert!(sandbox::effective_terminal(Role::BuilderStep, false, true));
        assert!(!sandbox::effective_terminal(Role::Fetch, false, true));
        assert!(!sandbox::effective_terminal(Role::Source, false, true));

        let non_utf8 = Path::new(OsStr::from_bytes(b"/checkout/bad\xffpath"));
        let err = sandbox::check_macos_fetch_paths(Role::Fetch, &[non_utf8])
            .unwrap_err()
            .to_string();
        assert!(err.contains("non-UTF8 checkout path"), "{err}");
        let ok = sandbox::check_macos_fetch_paths(Role::BuilderStep, &[non_utf8]);
        assert!(ok.is_ok());

        // Human output indicates profile-default terminal access when flag was false.
        let sb = SandboxPlan {
            profile: Profile::Build,
            role: "builder-step",
            writable: vec![],
            readable: vec![],
            grant_read: vec![],
            sockets: None,
            terminal_flag: false,
            terminal: true,
            network: "local",
            host_file: None,
            extra_read: vec![],
            git_worktrees: vec![],
        };
        let plan = DryRunPlan::build(
            Method::Rlimit,
            None,
            &CapSpec::new(1 << 30),
            &SoftLimits::default(),
            sample_admission(),
            Some(sb),
            Path::new("/bin/sh"),
            &[OsString::from("sh")],
        );
        let human = plan.format_human();
        let expected = "terminal=true (profile default)";
        assert!(human.contains(expected), "{human}");
    }

    #[test]
    fn format_path_distinguishes_newlines_backslashes_and_commas() {
        let with_nl = UnixString::from_path(Path::new("/dir/a\nb"));
        let with_lit = UnixString::from_path(Path::new(r"/dir/a\nb"));
        assert_ne!(with_nl.format_path(), with_lit.format_path());
        assert_eq!(with_nl.format_path(), r#""/dir/a\nb""#);
        assert_eq!(with_lit.format_path(), r#""/dir/a\\nb""#);

        let one = [UnixString::from_path(Path::new("/dir/a, /dir/b"))];
        let two = [
            UnixString::from_path(Path::new("/dir/a")),
            UnixString::from_path(Path::new("/dir/b")),
        ];
        assert_ne!(format_paths(&one), format_paths(&two));
        assert_eq!(format_paths(&one), r#""/dir/a, /dir/b""#);
        assert_eq!(format_paths(&two), r#""/dir/a", "/dir/b""#);
    }

    #[test]
    fn non_utf8_bytes_stay_distinct_from_replacement_char_in_json_and_human() {
        let raw = OsStr::from_bytes(b"a\xffb");
        let rep = OsStr::new("a\u{FFFD}b");
        let raw_val = UnixString::from_os_str(raw);
        let rep_val = UnixString::from_os_str(rep);
        assert_ne!(raw_val, rep_val);

        let raw_json = serde_json::to_value(&raw_val).unwrap();
        let rep_json = serde_json::to_value(&rep_val).unwrap();
        assert_ne!(raw_json, rep_json);
        assert_eq!(raw_json["bytes_hex"], "61ff62");
        assert_eq!(raw_json["utf8_lossy"], "a\u{FFFD}b");
        assert_eq!(rep_json, serde_json::json!("a\u{FFFD}b"));

        let argv = [
            OsString::from("echo"),
            raw.to_os_string(),
            rep.to_os_string(),
        ];
        let plan = DryRunPlan::build(
            Method::Rlimit,
            None,
            &CapSpec::new(512 << 20),
            &SoftLimits::default(),
            AdmissionPlan {
                mode: "none",
                counted_bytes: None,
                total_bytes: None,
                needed_available_bytes: None,
                detail: None,
            },
            None,
            Path::new("/bin/echo"),
            &argv,
        );
        let human = plan.format_human();
        assert!(human.contains(r#"b"a\xffb""#), "{human}");
        assert!(human.contains("\"a\u{FFFD}b\""), "{human}");
        let json: Value = serde_json::from_str(&plan.to_json().unwrap()).unwrap();
        assert_eq!(json["command"]["argv"][1]["bytes_hex"], "61ff62");
        assert_eq!(json["command"]["argv"][2], "a\u{FFFD}b");
    }

    #[test]
    fn method_probe_maps_variants() {
        assert_eq!(
            method_from_probe(&MethodProbe::ScopeUnconfirmed).0,
            Method::Scope
        );
        assert_eq!(
            method_from_probe(&MethodProbe::LinuxBusBusy).0,
            Method::Scope
        );
        let linux_rlimit = MethodProbe::LinuxRlimit("no bus".into());
        assert_eq!(method_from_probe(&linux_rlimit).0, Method::Rlimit);
        assert_eq!(
            method_from_probe(&MethodProbe::MacOsRlimit).0,
            Method::Rlimit
        );
    }

    #[test]
    fn admission_preview_uses_admission_settings_reader_and_accurate_loose_wording() {
        use crate::host::PreviewNested;

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("host.toml");
        // Real admission ignores unrelated cap keys like socket_calls=0.
        std::fs::write(&file, "[cap]\ntotal_gib = 1\nsocket_calls = 0\n").unwrap();
        let plan = admission_from_inputs(
            4 << 30,
            None,
            Some(&file),
            Ok(PreviewNested::Outside),
            Some(64 << 30),
        );
        assert_eq!(plan.mode, "share");
        assert_eq!(plan.total_bytes, Some(1 << 30));
        let detail = plan.detail.as_deref().unwrap_or_default();
        assert!(detail.contains("exceeds host cap total"), "{detail}");

        // Under count = "held", --expect and min(total_gib, RAM - reserve) govern fit.
        std::fs::write(
            &file,
            "[cap]\ncount = \"held\"\ntotal_gib = 100\nreserve_gib = 20\n",
        )
        .unwrap();
        let held_ok = admission_from_inputs(
            64 << 30,
            Some(10 << 30),
            Some(&file),
            Ok(PreviewNested::Outside),
            Some(64 << 30),
        );
        assert_eq!(held_ok.counted_bytes, Some(10 << 30));
        assert_eq!(held_ok.total_bytes, Some(44 << 30));
        assert_eq!(held_ok.needed_available_bytes, Some(30 << 30));
        assert_eq!(held_ok.detail, None);

        let held_big = admission_from_inputs(
            64 << 30,
            Some(50 << 30),
            Some(&file),
            Ok(PreviewNested::Outside),
            Some(64 << 30),
        );
        assert!(
            held_big
                .detail
                .as_deref()
                .unwrap_or_default()
                .contains("expectation exceeds host cap total (50G > 44G)"),
            "{held_big:?}"
        );

        // Fractional host RAM (e.g. 62.7 GiB -> 42.7 GiB effective total) never displays a
        // shortfall as equal rounded sizes like "(43G > 43G)".
        let gib = 1u64 << 30;
        let held_frac = admission_from_inputs(
            64 * gib,
            Some(42 * gib + (8 * gib) / 10),
            Some(&file),
            Ok(PreviewNested::Outside),
            Some(62 * gib + (7 * gib).div_ceil(10)),
        );
        assert!(
            held_frac
                .detail
                .as_deref()
                .unwrap_or_default()
                .contains("expectation exceeds host cap total (42.8G > 42.7G)"),
            "{held_frac:?}"
        );

        // Unsliced nested cap describes immediate check and possible refusal.
        let loose = admission_from_inputs(
            1 << 30,
            None,
            None,
            Ok(PreviewNested::Loose),
            Some(64 << 30),
        );
        assert_eq!(loose.mode, "loose");
        let detail = loose.detail.as_deref().unwrap_or_default();
        assert!(detail.contains("refuses if unavailable"), "{detail}");
        assert!(!detail.contains("would admit"), "{detail}");
    }

    #[test]
    fn human_output_escapes_control_characters() {
        let plan = DryRunPlan::build(
            Method::Rlimit,
            Some("bad\ndetail\x1b[31m".into()),
            &CapSpec::new(512 << 20),
            &SoftLimits::default(),
            AdmissionPlan {
                mode: "none",
                counted_bytes: None,
                total_bytes: None,
                needed_available_bytes: None,
                detail: None,
            },
            None,
            Path::new("/bin/echo"),
            &[OsString::from("echo"), OsString::from("line1\nline2")],
        );
        let text = plan.format_human();
        assert!(!text.contains('\x1b'), "{text}");
        assert!(text.contains("\\ndetail"), "{text}");
        assert!(text.contains("line1\\nline2"), "{text}");
    }
}
