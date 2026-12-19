use super::*;

/// Signed in, per the CLI's own status command; `None` when it cannot tell.
/// Kimi uses the saved OAuth credential: the caller wires the `[usage.kimi]`
/// managed profile into `creds` (hgl-ai#942), matching the bridge's sources.
pub fn signed_in(
    sys: &dyn System,
    creds: &hgl_ai_usage::auth::ProbeCredentials,
    rt: Runtime,
    bin: &Path,
) -> Option<bool> {
    let Ok(probe) = hgl_ai_usage::unattended::auth_probe(creds, rt) else {
        return Some(false);
    };
    let b = bin.display().to_string();
    let cmd = match rt {
        Runtime::Claude => Cmd::unattended(b).args(["auth", "status", "--json"]),
        Runtime::Codex => Cmd::unattended(b).args(["login", "status"]),
        // models checks both subscription and Gemini API-key logins without starting OAuth.
        Runtime::Agy => {
            let cmd = Cmd::unattended(b).arg(probe?);
            if sys.env().os == crate::Os::MacOs {
                cmd.env("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "1")
            } else {
                cmd
            }
        }
        Runtime::Kimi => return Some(creds.present(Runtime::Kimi)),
    };
    let o = sys.query(&cmd.timeout(PROBE)).ok()?;
    if o.timed_out || o.code.is_none() {
        return None;
    }
    match rt {
        Runtime::Claude => serde_json::from_str::<serde_json::Value>(&o.stdout)
            .ok()
            .and_then(|v| v.get("loggedIn").and_then(serde_json::Value::as_bool))
            .or(if o.ok() { None } else { Some(false) }),
        Runtime::Codex => Some(o.ok()),
        Runtime::Agy => Some(hgl_ai_usage::unattended::agy_has_models(
            o.ok(),
            o.stdout.as_bytes(),
        )),
        Runtime::Kimi => unreachable!("Kimi sign-in uses the saved OAuth credential"),
    }
}

pub(super) fn sign_in_fix(os: crate::Os, rt: Runtime) -> &'static str {
    match rt {
        Runtime::Claude => "`claude auth login`",
        Runtime::Codex => "`codex login`",
        Runtime::Agy if os == crate::Os::MacOs => {
            "run `AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1 agy` once and sign in"
        }
        Runtime::Agy => "run `agy` once and sign in",
        Runtime::Kimi => "`kimi login`",
    }
}

/// A session id no rollout has: `exec resume` loads the configuration, then fails
/// without a model turn.
const NO_SESSION: &str = "00000000-0000-0000-0000-000000000000";

/// The Codex CLI applies the permission profile a turn runs under (hgl-ai#59).
/// `codex profile`: `codex sandbox -P hgl_task` with the turn's overrides, a probe
/// directory under `work_root` writable, writes there; a CLI without profiles ignores the
/// overrides and runs read-only. `codex config`: the configuration (`config.toml` and the
/// overrides) loads under `--strict-config`, which every turn passes.
/// A codex login profile's directory (hgl-ai#2453): the probes run there, as its
/// turns do, with no inherited API key.
pub(super) struct CodexLogin<'a> {
    pub name: &'a str,
    pub dir: &'a Path,
}

pub(super) fn codex_checks(
    sys: &dyn System,
    bin: &Path,
    work_root: &Path,
    login: Option<&CodexLogin<'_>>,
) -> Vec<Check> {
    let suffix = login.map_or_else(String::new, |l| format!(" (profile {})", l.name));
    let bad = |name: &str, detail: String, fix: &str| {
        Check::fail(
            format!("{name}{suffix}"),
            format!("{detail}; a seat uses it"),
            fix,
        )
    };
    let unknown = |name: &str, detail: String| {
        Check::new(format!("{name}{suffix}"), Level::Warn, detail, None)
    };
    let ok = |name: &str, detail: String| Check::ok(format!("{name}{suffix}"), detail);
    let codex = || match login {
        None => Cmd::unattended(bin.display().to_string()),
        Some(l) => {
            let mut cmd = Cmd::unattended("/usr/bin/env");
            for key in hgl_ai_config::login::overriding_credentials(Runtime::Codex) {
                cmd = cmd.args(["-u", key]);
            }
            cmd.arg(bin.display().to_string())
                .env("CODEX_HOME", l.dir.display().to_string())
        }
    };
    let dir = work_root.join(format!(".doctor-codex-{}", std::process::id()));
    let profile = codex_profile(std::slice::from_ref(&dir));
    let overrides: Vec<String> = profile
        .iter()
        .flat_map(|c| ["-c".to_string(), c.clone()])
        .collect();
    let mut out = Vec::new();

    let name = "codex profile";
    let probe = dir.join("probe");
    out.push(match sys.mkdir(&dir) {
        Err(e) => unknown(name, format!("no probe directory {}: {e}", dir.display())),
        Ok(()) => {
            let cmd = codex()
                .args(["sandbox", "-P", CODEX_PROFILE, "-C"])
                .arg(dir.display().to_string())
                .args(overrides.iter().cloned())
                .args(["--", "sh", "-c", ": > \"$1\"", "sh"])
                .arg(probe.display().to_string())
                .timeout(PROBE);
            let o = sys.query(&cmd);
            let wrote = sys.exists(&probe);
            let _ = sys.remove_dir_all(&dir);
            match o {
                Err(e) => unknown(name, format!("`codex sandbox`: {e}")),
                Ok(o) if o.timed_out => unknown(name, "`codex sandbox` timed out".into()),
                Ok(o) if o.ok() && wrote => ok(
                    name,
                    format!("`codex sandbox -P {CODEX_PROFILE}` writes the task directory"),
                ),
                Ok(o) => bad(
                    name,
                    format!(
                        "`codex sandbox -P {CODEX_PROFILE}` did not write ({}: {}); \
                         turns would run read-only, without network",
                        o.status_text(),
                        o.detail()
                    ),
                    "upgrade codex to one with permission profiles (0.172.0 has them)",
                ),
            }
        }
    });

    let name = "codex config";
    let cmd = codex()
        .args(["exec", "resume", "--strict-config"])
        .args(overrides)
        .args(["--skip-git-repo-check", NO_SESSION, "-"])
        .timeout(PROBE);
    out.push(match sys.query(&cmd) {
        Err(e) => unknown(name, format!("`codex exec resume`: {e}")),
        Ok(o) if o.timed_out => unknown(name, "`codex exec resume` timed out".into()),
        Ok(o) => {
            let text = format!("{}\n{}", o.stderr, o.stdout);
            if text.contains("unknown configuration field")
                || text.contains("Error loading config")
                || text.contains("--strict-config")
            {
                let line = text
                    .lines()
                    .find(|l| l.contains("unknown configuration field") || l.contains("strict"))
                    .map_or_else(|| o.detail(), |l| l.trim().to_string());
                bad(
                    name,
                    format!("rejected under `--strict-config`, so every turn fails: {line}"),
                    "remove the field from that codex home's `config.toml`, or upgrade codex",
                )
            } else if text.contains("No prompt provided") {
                ok(name, "loads under `--strict-config`".into())
            } else {
                unknown(name, format!("could not tell: {}", o.detail()))
            }
        }
    });
    out
}

pub(super) fn seat_uses(cfg: Option<&Config>, rt: Runtime) -> bool {
    cfg.is_some_and(|c| c.seat_uses_runtime(rt))
}
