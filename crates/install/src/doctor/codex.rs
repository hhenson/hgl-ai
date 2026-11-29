use super::*;

/// Signed in, per the CLI's own status command; `None` when it cannot tell.
pub fn signed_in(sys: &dyn System, rt: Runtime, bin: &Path) -> Option<bool> {
    let b = bin.display().to_string();
    let cmd = match rt {
        Runtime::Claude => Cmd::new(b).args(["auth", "status", "--json"]),
        Runtime::Codex => Cmd::new(b).args(["login", "status"]),
        // No status command: listing models needs a session but no model turn.
        Runtime::Agy => Cmd::new(b).arg("models"),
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
        Runtime::Agy => Some(
            o.ok()
                && o.stdout
                    .lines()
                    .any(|l| !l.trim().is_empty() && !l.starts_with("Fetching")),
        ),
    }
}

pub(super) fn sign_in_fix(rt: Runtime) -> &'static str {
    match rt {
        Runtime::Claude => "`claude auth login`",
        Runtime::Codex => "`codex login`",
        Runtime::Agy => "run `agy` once and sign in",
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
pub(super) fn codex_checks(
    sys: &dyn System,
    bin: &Path,
    work_root: &Path,
    used: bool,
) -> Vec<Check> {
    let bad = |name: &str, detail: String, fix: &str| {
        if used {
            Check::fail(name, format!("{detail}; a seat uses it"), fix)
        } else {
            Check::warn(name, detail, fix)
        }
    };
    let unknown = |name: &str, detail: String| Check::new(name, Level::Warn, detail, None);
    let b = bin.display().to_string();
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
            let cmd = Cmd::new(b.clone())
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
                Ok(o) if o.ok() && wrote => Check::ok(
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
    let cmd = Cmd::new(b)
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
                    "remove the field from codex's `config.toml`, or upgrade codex",
                )
            } else if text.contains("No prompt provided") {
                Check::ok(name, "loads under `--strict-config`")
            } else {
                unknown(name, format!("could not tell: {}", o.detail()))
            }
        }
    });
    out
}

pub(super) fn seat_uses(cfg: Option<&Config>, rt: Runtime) -> bool {
    cfg.is_some_and(|c| {
        c.seats
            .iter()
            .any(|s| s.binding.runtime == rt || s.fallback.iter().any(|b| b.runtime == rt))
    })
}
