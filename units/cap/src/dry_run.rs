//! Non-destructive inspection of `hgl-ai cap --dry-run [--json]`.
//!
//! Validates flags, limits, and sandbox profile/path combinations using the same rules as
//! a real run, and resolves the effective method, admission mode, sandbox plan, and command
//! argv without acquiring admission locks or spawning any child process.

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
    pub address_limit: bool,
    pub soft: SoftLimitsPlan,
}

/// Non-destructive admission plan (never acquires locks or binds sockets).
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
    pub executable: String,
    pub argv: Vec<String>,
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

#[cfg(any(target_os = "linux", test))]
fn admission_metrics(mem_bytes: u64, settings: crate::settings::CapSettings) -> (u64, u64, u64) {
    let total = u64::from(settings.total_gib) << 30;
    let reserve = u64::from(settings.reserve_gib) << 30;
    let counted = (u128::from(mem_bytes) * u128::from(settings.count_percent)).div_ceil(100);
    let counted = u64::try_from(counted).unwrap_or(u64::MAX);
    let start = (u128::from(mem_bytes) * u128::from(settings.start_percent)).div_ceil(100);
    let needed = reserve.saturating_add(u64::try_from(start).unwrap_or(u64::MAX));
    (counted, total, needed)
}

#[cfg(target_os = "linux")]
fn inspect_admission(mem_bytes: u64) -> AdmissionPlan {
    use crate::admission::{self, PreviewNested};
    use crate::settings::{CapSettings, SettingsLoad};

    if std::env::var_os(crate::POOLED_ENV).is_some() {
        return AdmissionPlan {
            mode: "exempt",
            counted_bytes: None,
            total_bytes: None,
            needed_available_bytes: None,
            detail: Some("HGL_AI_STEP_POOLED is set; no host share needed".into()),
        };
    }
    if admission::confined() {
        return match admission::in_sandbox() {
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
    let (settings, settings_note) = match hgl_ai_kit::settings::default_path() {
        Ok(path) => match crate::settings::inspect(&path) {
            SettingsLoad::Loaded(s) | SettingsLoad::Absent(s) => (s, None),
            SettingsLoad::Invalid(why) => (
                CapSettings::default(),
                Some(format!("invalid host settings ({why}); defaults apply")),
            ),
        },
        Err(_) => (CapSettings::default(), None),
    };
    let (counted, total, needed) = admission_metrics(mem_bytes, settings);
    let fit_note = if counted > total {
        let (c, t) = (format_size(counted), format_size(total));
        Some(format!("exceeds host cap total ({c} > {t})"))
    } else if admission::host_ram().is_ok_and(|ram| needed > ram) {
        let needed_str = format_size(needed);
        Some(format!(
            "needs {needed_str} available, which exceeds host RAM"
        ))
    } else {
        settings_note
    };
    match admission::preview_nested(share.as_deref(), slice.as_deref()) {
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
            detail: fit_note.or_else(|| {
                Some("inside an unsliced outer cap; would admit without waiting".into())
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

#[cfg(not(target_os = "linux"))]
fn inspect_admission(_mem_bytes: u64) -> AdmissionPlan {
    AdmissionPlan {
        mode: "none",
        counted_bytes: None,
        total_bytes: None,
        needed_available_bytes: None,
        detail: Some("host-wide admission is Linux-only".into()),
    }
}

/// Validate flags and sandbox options and inspect live method and admission without
/// acquiring admission locks or spawning any child process.
pub fn inspect(
    spec: &CapSpec,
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
        sandbox.sockets,
        sandbox.terminal,
        executable,
        args,
    )?;
    let (method, method_detail) = method_from_probe(&health::probe_method());
    let admission = inspect_admission(spec.mem_bytes);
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
            address_limit: spec.address_limit,
            soft: soft_plan,
        };
        let command = CommandPlan {
            executable: executable.to_string_lossy().into_owned(),
            argv: argv
                .iter()
                .map(|arg| arg.to_string_lossy().into_owned())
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
        let addr = self.limits.address_limit;
        let address_limit = if addr { "on" } else { "off" };
        let mut lines = vec![
            "dry-run: hgl-ai cap (no process spawned, no admission lock acquired)".to_owned(),
            method_line,
            format!(
                "memory: {} ({} bytes, address-limit: {address_limit})",
                self.limits.mem, self.limits.mem_bytes
            ),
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
                lines.push(format!(
                    "sandbox: profile={} role={} network={} terminal={}",
                    sb.profile.name(),
                    sb.role,
                    sb.network,
                    sb.terminal
                ));
                lines.push(format!("  writable: {}", format_paths(&sb.writable)));
                lines.push(format!("  readable: {}", format_paths(&sb.readable)));
                let sockets = sb
                    .sockets
                    .as_deref()
                    .map_or_else(|| "none".to_owned(), health::sanitize);
                lines.push(format!("  sockets: {sockets}"));
                if let Some(host_file) = &sb.host_file {
                    lines.push(format!("  host-file: {}", health::sanitize(host_file)));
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
        let argv: Vec<String> = self
            .command
            .argv
            .iter()
            .map(|a| format!("{:?}", health::sanitize(a)))
            .collect();
        lines.push(format!(
            "command: {} [{}]",
            health::sanitize(&self.command.executable),
            argv.join(", ")
        ));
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

fn format_paths(paths: &[String]) -> String {
    if paths.is_empty() {
        "none".to_owned()
    } else {
        paths
            .iter()
            .map(|p| health::sanitize(p.as_str()))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::CapSettings;
    use serde_json::Value;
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
    fn unsandboxed_plan_renders_human_and_json() {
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
            human.contains(r#"command: /bin/sh ["sh", "-c", "true"]"#),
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
    }

    #[test]
    fn sandbox_plan_resolves_paths_and_implicit_seat_profile() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let work = root.join("work");
        let src = root.join("src");
        let sock = work.join("sock");
        for path in [&work, &src, &sock] {
            std::fs::create_dir_all(path).unwrap();
        }
        let program = Path::new("/bin/sh");

        // No sandbox flags -> unsandboxed.
        let none = sandbox::plan(None, &[], &[], None, false, program, &[]).unwrap();
        assert!(none.is_none());

        // Directories or --terminal alone select `seat`.
        let implicit = sandbox::plan(
            None,
            std::slice::from_ref(&work),
            std::slice::from_ref(&src),
            None,
            true,
            program,
            &[],
        )
        .unwrap()
        .unwrap();
        assert_eq!(implicit.profile, Profile::Seat);
        assert_eq!(implicit.role, "seat");
        assert_eq!(implicit.writable, vec![work.to_string_lossy().into_owned()]);
        assert_eq!(implicit.readable, vec![src.to_string_lossy().into_owned()]);
        assert_eq!(implicit.sockets, None);
        assert!(implicit.terminal);

        // Explicit build profile with readable source and writable build subdir inside it.
        let build_dir = src.join("build");
        std::fs::create_dir(&build_dir).unwrap();
        #[cfg(target_os = "linux")]
        let sockets_arg = Some(sock.as_path());
        #[cfg(not(target_os = "linux"))]
        let sockets_arg: Option<&Path> = None;
        let build_plan = sandbox::plan(
            Some(Profile::Build),
            &[work.clone(), build_dir.clone()],
            std::slice::from_ref(&src),
            sockets_arg,
            false,
            program,
            &[],
        )
        .unwrap()
        .unwrap();
        assert_eq!(build_plan.profile, Profile::Build);
        assert_eq!(build_plan.role, "builder-step");
        assert_eq!(build_plan.writable.len(), 2);
        assert_eq!(
            build_plan.readable,
            vec![src.to_string_lossy().into_owned()]
        );
        #[cfg(target_os = "linux")]
        assert_eq!(
            build_plan.sockets,
            Some(sock.to_string_lossy().into_owned())
        );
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
        assert!(
            human.contains("sandbox: profile=build role=builder-step"),
            "{human}"
        );
        assert!(human.contains(work_str.as_ref()), "{human}");
        assert!(human.contains(src_str.as_ref()), "{human}");
        let json: Value = serde_json::from_str(&full.to_json().unwrap()).unwrap();
        assert_eq!(json["method"], "scope");
        assert_eq!(json["sandbox"]["profile"], "build");
        assert_eq!(json["sandbox"]["role"], "builder-step");
    }

    #[test]
    fn sandbox_plan_refuses_invalid_profile_and_path_combinations() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let work = root.join("work");
        let inside = work.join("inside");
        let outside = root.join("outside");
        let link = root.join("link");
        for path in [&inside, &outside] {
            std::fs::create_dir_all(path).unwrap();
        }
        std::os::unix::fs::symlink(&work, &link).unwrap();
        let program = Path::new("/bin/sh");

        // --terminal refused for fetch and source.
        let fetch_term = sandbox::plan(Some(Profile::Fetch), &[], &[], None, true, program, &[]);
        let err = fetch_term.unwrap_err().to_string();
        assert!(err.contains("fetch profile has no terminals"), "{err}");
        let source_term = sandbox::plan(Some(Profile::Source), &[], &[], None, true, program, &[]);
        let err = source_term.unwrap_err().to_string();
        assert!(err.contains("source profile has no terminals"), "{err}");

        // --readable inside --writable is refused.
        let nested_read = sandbox::plan(
            Some(Profile::Build),
            std::slice::from_ref(&work),
            std::slice::from_ref(&inside),
            None,
            false,
            program,
            &[],
        );
        let err = nested_read.unwrap_err().to_string();
        assert!(
            err.contains("readable directory is inside a writable one"),
            "{err}"
        );

        // fetch refuses any writable overlap with a readable checkout.
        let fetch_overlap = sandbox::plan(
            Some(Profile::Fetch),
            std::slice::from_ref(&inside),
            std::slice::from_ref(&work),
            None,
            false,
            program,
            &[],
        );
        let err = fetch_overlap.unwrap_err().to_string();
        assert!(err.contains("fetch writes overlap the checkout"), "{err}");

        // Symlinked grant directories are refused.
        assert!(
            sandbox::plan(
                Some(Profile::Seat),
                std::slice::from_ref(&link),
                &[],
                None,
                false,
                program,
                &[],
            )
            .is_err()
        );

        // --sockets outside writable (Linux) or refused on non-Linux; source always refuses it.
        let sock_outside = sandbox::plan(
            Some(Profile::Seat),
            std::slice::from_ref(&work),
            &[],
            Some(&outside),
            false,
            program,
            &[],
        );
        assert!(sock_outside.is_err());
        let sock_source = sandbox::plan(
            Some(Profile::Source),
            std::slice::from_ref(&work),
            &[],
            Some(&inside),
            false,
            program,
            &[],
        );
        assert!(sock_source.is_err());
    }

    #[test]
    fn method_probe_and_admission_metrics_match_cap_rules() {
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

        let settings = CapSettings::default();
        let (counted, total, needed) = admission_metrics(10 << 30, settings);
        assert_eq!(counted, 4 << 30);
        assert_eq!(total, 400 << 30);
        assert_eq!(needed, (20 << 30) + ((10u64 << 30) / 4));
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
