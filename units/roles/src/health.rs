//! Offline diagnostic health checks (`hgl-ai roles health [--json]`, `health.v1`).
//!
//! Checks local readiness for turn execution without contacting a hub or spawning turns:
//! - `git`: `git --version` succeeds with a recognizable Git version (bounded stdout/stderr).
//! - `settings`: `[roles]` host-file settings parse cleanly and report effective tuning values.
//! - `tools`: `PATH` `hgl-ai` install root (and `HGL_AI_ROOT` when set) registers and provides
//!   executable `tree` and `cap` sibling units. It warns with the names of the groups that
//!   a prompt would name and that are missing there.

use crate::limits::{self, Limits, SettingsInspect};
use crate::{Env, redact};
use anyhow::Result;
use hgl_ai_kit::command::{Command, Ctx, Done, Usage, WithValue, run_parsed};
use hgl_ai_kit::settings;
use hgl_ai_kit::way::{self, Check};
use regex::Regex;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::LazyLock;

pub const USAGE: &str = "usage: hgl-ai roles health [--json] [--host-file FILE]";
const DETAIL_MAX_BYTES: usize = 1024;
const GIT_OUTPUT_LIMIT: u64 = 4096;
const MAX_MANIFEST_BYTES: usize = 1 << 20;
const SIBLING_UNITS: [&str; 2] = ["tree", "cap"];

/// Check raw CLI arguments for `health` usage errors (extra arguments or `--request`)
/// before `hgl_ai_kit::command::parse` opens files or reads stdin, so malformed JSON
/// or an open stdin still returns `Usage` (exit 2) without blocking.
pub fn usage_error(args: &[String]) -> Option<Usage> {
    let mut words = Vec::new();
    let mut has_request = false;
    let mut missing_host_file = false;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(f, v)| (f, Some(v)));
        match flag {
            "--json" if inline.is_none() => {}
            "--host-file" => {
                if inline.is_none() && it.next().is_none() {
                    missing_host_file = true;
                }
            }
            "--request" => {
                has_request = true;
                if inline.is_none() {
                    it.next();
                }
            }
            _ => words.push(arg.as_str()),
        }
    }
    let rest = match words.as_slice() {
        ["roles", "health", rest @ ..] | ["health", rest @ ..] => rest,
        _ => return None,
    };
    if missing_host_file {
        return Some(Usage("--host-file needs a file".into()));
    }
    if let Some(extra) = rest.first() {
        let msg = format!("unexpected argument {extra:?}; {USAGE}");
        return Some(Usage(msg));
    }
    if has_request {
        let msg = format!("health takes no --request; {USAGE}");
        return Some(Usage(msg));
    }
    None
}

/// Dispatch CLI arguments while rejecting invalid `health` invocations before decoding
/// any `--request` payload.
pub fn run_args(
    cmd: &dyn Command,
    args: &[String],
    parse: impl FnOnce(&[String], &mut dyn Read) -> Result<Ctx>,
    stdin: &mut dyn Read,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let parsed = match usage_error(args) {
        Some(usage) => Err(usage.into()),
        None => parse(args, stdin),
    };
    run_parsed(cmd, args, parsed, stdin, out, err)
}

/// Handle `roles health` or bare `health` offline before starting a Tokio runtime.
pub(crate) fn try_run(cmd: &dyn Command, ctx: &Ctx) -> Option<Result<Done>> {
    let words: Vec<&str> = ctx.args.iter().map(String::as_str).collect();
    let rest = match words.as_slice() {
        ["roles", "health", rest @ ..] | ["health", rest @ ..] => rest,
        _ => return None,
    };
    Some(run_health(cmd, ctx, rest))
}

pub(crate) fn run_health(cmd: &dyn Command, ctx: &Ctx, rest: &[&str]) -> Result<Done> {
    if let Some(extra) = rest.first() {
        let msg = format!("unexpected argument {extra:?}; {USAGE}");
        return Err(Usage(msg).into());
    }
    if ctx.request.is_some() {
        let msg = format!("health takes no --request; {USAGE}");
        return Err(Usage(msg).into());
    }
    let checks = cmd.checks(ctx);
    render(cmd, &checks)
}

pub(crate) fn render(cmd: &dyn Command, checks: &[Check]) -> Result<Done> {
    let value = way::health(cmd.unit(), cmd.version(), checks);
    let lines: Vec<String> = checks.iter().map(Check::line).collect();
    let joined = lines.join("\n");
    let text = format!("{} {}\n{joined}", cmd.unit(), cmd.version());
    if way::any_fail(checks) {
        let err = anyhow::anyhow!("a check failed");
        return Err(WithValue::new(err, value).text(text).into());
    }
    Ok(Done::new(value, text))
}

/// Collect live local readiness checks for `roles`.
pub fn checks(env: &Env, host_file: Option<&Path>) -> Vec<Check> {
    let path_override: Option<OsString> = if env.is_empty() {
        None
    } else {
        Some(env.get(OsStr::new("PATH")).cloned().unwrap_or_default())
    };
    let mut checks = checks_with(
        host_file,
        |key| env_var(env, key),
        |_| {
            // Health must not write the last-good settings or take their lock.
            let path = host_file
                .map(Path::to_owned)
                .or_else(|| settings::host_file_from(|key| env_var(env, key)).ok());
            let limits = match path.as_deref().map(limits::inspect_file) {
                Some(SettingsInspect::Loaded(limits)) => limits,
                _ => Limits::default(),
            };
            probe_git(path_override.as_deref(), &limits)
        },
    );
    let mut state_env = Env::new();
    for key in ["XDG_STATE_HOME", "HOME"] {
        if let Some(value) = env_var(env, key) {
            state_env.insert(key.into(), value);
        }
    }
    if let Some((detail, refusal)) = crate::turn::state_path(&state_env)
        .ok()
        .and_then(|dir| limits::live::health(&dir))
    {
        let check = match refusal {
            Some(why) => Check::warn(
                "rules-settings",
                format!("{why}. {detail}"),
                "correct the roles overrides in the rules document",
            ),
            None => Check::ok("rules-settings", detail),
        };
        checks.push(sanitize_check(check));
    }
    checks
}

pub(crate) fn checks_with(
    host_file: Option<&Path>,
    var: impl Fn(&str) -> Option<OsString>,
    git_probe: impl FnOnce(Option<&OsStr>) -> std::result::Result<String, String>,
) -> Vec<Check> {
    let env_path = var("PATH");
    let git = check_git(env_path.as_deref(), git_probe);
    let settings = check_settings_from(host_file, &var);
    let tools = check_tools_from(&var);
    [git, settings, tools]
        .into_iter()
        .map(sanitize_check)
        .collect()
}

fn env_var(env: &Env, key: &str) -> Option<OsString> {
    if env.is_empty() {
        std::env::var_os(key)
    } else {
        env.get(OsStr::new(key)).cloned()
    }
}

fn clean_detail(text: &str) -> String {
    let masked = redact::credentials(text);
    redact::cut(redact::escape(&masked), DETAIL_MAX_BYTES)
}

fn sanitize_check(mut check: Check) -> Check {
    check.detail = clean_detail(&check.detail);
    check.fix = check.fix.map(|fix| clean_detail(&fix));
    check
}

fn is_git_version(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("git version ") else {
        return false;
    };
    let Some(token) = rest.split_whitespace().next() else {
        return false;
    };
    let mut parts = token.split('.');
    let major = parts.next().unwrap_or_default();
    let minor = parts.next().unwrap_or_default();
    !major.is_empty()
        && major.bytes().all(|b| b.is_ascii_digit())
        && !minor.is_empty()
        && minor.bytes().all(|b| b.is_ascii_digit())
}

pub(crate) fn parse_git_version(
    ok: bool,
    code: Option<i32>,
    stdout: &[u8],
    stderr: &[u8],
) -> std::result::Result<String, String> {
    if !ok {
        let stderr = String::from_utf8_lossy(stderr);
        let first = stderr.lines().next().unwrap_or_default().trim();
        let code_text = match code {
            Some(c) => format!("exit {c}"),
            None => "signal".to_owned(),
        };
        return if first.is_empty() {
            Err(format!("git --version failed ({code_text})"))
        } else {
            Err(format!("git --version failed ({code_text}): {first}"))
        };
    }
    let stdout = String::from_utf8_lossy(stdout);
    let first = stdout.lines().next().unwrap_or_default().trim();
    if first.is_empty() {
        return Err("git --version produced no output".into());
    }
    if !is_git_version(first) {
        return Err(format!("unexpected git --version output: {first}"));
    }
    Ok(first.to_owned())
}

fn probe_git(env_path: Option<&OsStr>, limits: &Limits) -> std::result::Result<String, String> {
    // Called by synchronous health, including from programs with their own runtime.
    std::thread::scope(|scope| {
        scope
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| format!("starting git probe: {e}"))?;
                runtime.block_on(git_version(env_path, limits))
            })
            .join()
            .unwrap_or_else(|_| Err("git probe failed".into()))
    })
}

async fn git_version(
    env_path: Option<&OsStr>,
    limits: &Limits,
) -> std::result::Result<String, String> {
    let mut cmd = std::process::Command::new("git");
    cmd.arg("--version")
        .current_dir(Path::new("/"))
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove(crate::endpoint::ENDPOINT_ENV)
        .env_remove(crate::endpoint::TOKEN_ENV)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(path) = env_path {
        cmd.env("PATH", path);
    }
    let out = crate::child::first_with_limits(
        &mut cmd.into(),
        &crate::child::Stop::new(&Env::new()),
        Some(&limits::HELP_ANSWER),
        crate::child::Prefix::Bytes(GIT_OUTPUT_LIMIT),
        Some(limits),
    )
    .await
    .map_err(|e| format!("cannot run git: {e}"))?
    .map_err(|why| format!("git --version: {why}"))?;
    let stderr = &out.stderr[..out.stderr.len().min(GIT_OUTPUT_LIMIT as usize)];
    parse_git_version(out.status.success(), out.status.code(), &out.stdout, stderr)
}

fn check_git(
    env_path: Option<&OsStr>,
    git_probe: impl FnOnce(Option<&OsStr>) -> std::result::Result<String, String>,
) -> Check {
    let fix = "install git and ensure it is on PATH";
    match git_probe(env_path) {
        Ok(version) => Check::ok("git", version),
        Err(why) => Check::fail("git", why, fix),
    }
}

pub(crate) fn check_settings_from(
    host_file: Option<&Path>,
    var: impl Fn(&str) -> Option<OsString>,
) -> Check {
    let invalid_fix = "correct [roles] in the host file";
    let tree_fix = "correct clone_url in [tree] of the host file";
    if let Some(path) = host_file {
        let shown = path.display();
        return match limits::inspect_file(path) {
            SettingsInspect::Loaded(limits) => {
                let summary = limits.summary();
                Check::ok("settings", format!("{summary} ({shown})"))
            }
            SettingsInspect::Absent(limits) => {
                let summary = limits.summary();
                let detail = format!("defaults active: {summary} (host file not found at {shown})");
                let fix = "create the host file or check --host-file";
                Check::warn("settings", detail, fix)
            }
            SettingsInspect::Invalid(why) => Check::fail("settings", why, invalid_fix),
            SettingsInspect::InvalidTreeUrl(why) => Check::fail("settings", why, tree_fix),
        };
    }

    match settings::host_file_from(var) {
        Ok(path) => {
            let shown = path.display();
            match limits::inspect_file(&path) {
                SettingsInspect::Loaded(limits) => {
                    let summary = limits.summary();
                    Check::ok("settings", format!("{summary} ({shown})"))
                }
                SettingsInspect::Absent(limits) => {
                    let summary = limits.summary();
                    let detail = format!("defaults: {summary} (no host file at {shown})");
                    Check::ok("settings", detail)
                }
                SettingsInspect::Invalid(why) => Check::fail("settings", why, invalid_fix),
                SettingsInspect::InvalidTreeUrl(why) => Check::fail("settings", why, tree_fix),
            }
        }
        Err(err) => {
            let summary = Limits::default().summary();
            let detail = format!("cannot resolve default host file ({err}); defaults: {summary}");
            let fix = "set HGL_AI_HOST_FILE, XDG_CONFIG_HOME or HOME, or pass --host-file";
            Check::warn("settings", detail, fix)
        }
    }
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    meta.is_file()
        && meta.permissions().mode() & 0o111 != 0
        && rustix::fs::access(path, rustix::fs::Access::EXEC_OK).is_ok()
}

fn find_on_path(name: &str, path_var: Option<&OsStr>) -> Option<PathBuf> {
    let path_var = path_var?;
    let bin = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    for dir in std::env::split_paths(path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(&bin);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn unit_binary(root: &Path, unit: &str) -> PathBuf {
    let bin = format!("hgl-ai-{unit}{}", std::env::consts::EXE_SUFFIX);
    root.join("units").join(unit).join("bin").join(bin)
}

#[derive(serde::Deserialize)]
struct UnitManifest {
    name: String,
    job: String,
    platforms: Vec<String>,
    #[serde(default)]
    provides: Vec<String>,
    #[serde(default)]
    consumes: Vec<String>,
    #[serde(default)]
    commands: BTreeSet<String>,
}

impl UnitManifest {
    fn parse(text: &str) -> std::result::Result<Self, String> {
        static NAME: LazyLock<Regex> =
            LazyLock::new(|| Regex::new("^[a-z][a-z0-9-]*$").expect("valid name regex"));
        static PLATFORM: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new("^(linux|macos|windows)-(x86_64|arm64)$").expect("valid platform regex")
        });
        static ID: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"^[a-z][a-z0-9_-]*(\.[a-z][a-z0-9_-]*)*\.v[1-9][0-9]*$")
                .expect("valid id regex")
        });

        let unit: Self = toml::from_str(text).map_err(|e| e.message().to_owned())?;
        if unit.name.len() > 32
            || !NAME.is_match(&unit.name)
            || unit.job.is_empty()
            || !unit.commands.iter().all(|s| NAME.is_match(s))
            || !unit.platforms.iter().all(|s| PLATFORM.is_match(s))
            || !unit
                .provides
                .iter()
                .chain(&unit.consumes)
                .all(|s| ID.is_match(s))
        {
            return Err("invalid file.unit.v1".into());
        }
        Ok(unit)
    }
}

fn read_manifest(path: &Path) -> std::io::Result<String> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    if !f.metadata()?.is_file() {
        return Err(std::io::Error::other("not a regular file"));
    }
    let mut buf = Vec::new();
    let limit = MAX_MANIFEST_BYTES as u64 + 1;
    f.take(limit).read_to_end(&mut buf)?;
    if buf.len() > MAX_MANIFEST_BYTES {
        let msg = format!("manifest exceeds {MAX_MANIFEST_BYTES} bytes");
        return Err(std::io::Error::other(msg));
    }
    let err = |_| std::io::Error::other("manifest is not UTF-8");
    String::from_utf8(buf).map_err(err)
}

/// Which of [`crate::groups::NAMED`] the install lacks, or why it cannot run a turn.
fn inspect_install_root(root: &Path) -> std::result::Result<Vec<&'static str>, String> {
    if !std::fs::metadata(root).is_ok_and(|m| m.is_dir()) {
        return Err(format!("{} is not an existing directory", root.display()));
    }
    let units_dir = root.join("units");
    let entries = match std::fs::read_dir(&units_dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let why = format!(
                "no units/ directory under {} (missing tree, cap)",
                root.display()
            );
            return Err(with_missing(why, &crate::groups::NAMED));
        }
        Err(e) => return Err(format!("cannot read {}: {e}", units_dir.display())),
    };

    let mut owners: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("reading {}: {e}", units_dir.display()))?;
        let manifest = entry.path().join("unit.toml");
        let text = match read_manifest(&manifest) {
            Ok(text) => text,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                continue;
            }
            Err(e) => return Err(format!("cannot read {}: {e}", manifest.display())),
        };
        let unit = UnitManifest::parse(&text)
            .map_err(|why| format!("invalid {}: {why}", manifest.display()))?;
        if entry.file_name() != unit.name.as_str() {
            return Err(format!(
                "{}: unit name differs from its directory",
                manifest.display()
            ));
        }
        for group in unit.commands {
            let list = owners.entry(group).or_default();
            list.push(unit.name.clone());
            list.sort();
        }
    }

    let mut problems = Vec::new();
    for group in SIBLING_UNITS {
        match owners.get(group).map(Vec::as_slice) {
            None | Some([]) => {
                problems.push(format!("{group} not registered in units/*/unit.toml"));
            }
            Some([unit]) => {
                if !runs(root, unit) {
                    problems.push(format!("{group} binary missing or not executable"));
                }
            }
            Some(many) => {
                let joined = many.join(", ");
                problems.push(format!("{group} claimed by multiple units: {joined}"));
            }
        }
    }
    let answers = |group: &str| {
        let owners = owners.get(group).map(Vec::as_slice);
        matches!(owners, Some([unit]) if runs(root, unit))
    };
    let named = crate::groups::NAMED.into_iter();
    let missing: Vec<_> = named.filter(|group| !answers(group)).collect();
    if problems.is_empty() {
        Ok(missing)
    } else {
        Err(with_missing(problems.join("; "), &missing))
    }
}

/// Whether the program of `unit` is there to be started.
fn runs(root: &Path, unit: &str) -> bool {
    is_executable_file(&unit_binary(root, unit))
}

fn install_root(cli: &Path) -> Option<PathBuf> {
    let resolved = canonical_or_self(cli);
    Some(resolved.parent()?.parent()?.to_path_buf())
}

fn with_missing(detail: String, missing: &[&str]) -> String {
    if missing.is_empty() {
        return detail;
    }
    format!("{detail}; missing groups: {}", missing.join(", "))
}

/// `detail` of a usable install, as a warning where it lacks `missing`.
fn tools_ready(detail: String, missing: &[&str]) -> Check {
    if missing.is_empty() {
        return Check::ok("tools", detail);
    }
    let detail = with_missing(detail, missing);
    let fix = "install the units of the missing groups under the hgl-ai install root";
    Check::warn("tools", detail, fix)
}

fn canonical_or_self(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

pub(crate) fn check_tools_from(var: impl Fn(&str) -> Option<OsString>) -> Check {
    let path_var = var("PATH");
    let cli_on_path = find_on_path("hgl-ai", path_var.as_deref());
    let root_var = var("HGL_AI_ROOT")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);

    if let Some(root) = root_var {
        let shown = root.display();
        let root_missing = match inspect_install_root(&root) {
            Ok(missing) => missing,
            Err(why) => {
                let detail = format!("HGL_AI_ROOT ({shown}): {why}");
                let fix =
                    "install tree and cap with unit.toml under HGL_AI_ROOT or fix HGL_AI_ROOT";
                return Check::fail("tools", detail, fix);
            }
        };
        let Some(cli_path) = cli_on_path else {
            let cli_in_root = root
                .join("bin")
                .join(format!("hgl-ai{}", std::env::consts::EXE_SUFFIX));
            if is_executable_file(&cli_in_root) {
                let detail = format!("HGL_AI_ROOT ({shown}): tree, cap ready, hgl-ai not on PATH");
                let fix = "add HGL_AI_ROOT/bin to PATH";
                return Check::warn("tools", with_missing(detail, &root_missing), fix);
            }
            let detail = format!("HGL_AI_ROOT ({shown}): tree, cap ready, hgl-ai not found");
            let fix = "install hgl-ai on PATH";
            return Check::warn("tools", with_missing(detail, &root_missing), fix);
        };
        let cli_shown = cli_path.display();
        let Some(path_root) = install_root(&cli_path) else {
            let detail = format!(
                "PATH hgl-ai ({cli_shown}) has no install root; \
                 roles does not forward HGL_AI_ROOT ({shown})"
            );
            let fix = "put HGL_AI_ROOT/bin first on PATH";
            return Check::fail("tools", detail, fix);
        };
        let missing = match inspect_install_root(&path_root) {
            Ok(missing) => missing,
            Err(why) => {
                let detail = format!(
                    "PATH hgl-ai ({cli_shown}) cannot dispatch tree/cap ({why}); \
                     roles does not forward HGL_AI_ROOT ({shown})"
                );
                let fix = "put HGL_AI_ROOT/bin first on PATH or repair the PATH install root";
                return Check::fail("tools", detail, fix);
            }
        };
        if canonical_or_self(&path_root) != canonical_or_self(&root) {
            let path_shown = path_root.display();
            let detail = format!(
                "PATH hgl-ai uses {path_shown} (tree, cap ready), differing from \
                 HGL_AI_ROOT ({shown}) which roles does not forward"
            );
            let fix = "align PATH and HGL_AI_ROOT";
            return Check::warn("tools", with_missing(detail, &missing), fix);
        }
        let detail = format!("HGL_AI_ROOT ({shown}): tree, cap ready; hgl-ai on PATH");
        return tools_ready(detail, &missing);
    }

    if let Some(cli_path) = cli_on_path {
        let cli_shown = cli_path.display();
        let Some(path_root) = install_root(&cli_path) else {
            let detail =
                format!("hgl-ai on PATH ({cli_shown}) has no install root (missing tree, cap)");
            let fix = "install hgl-ai, tree, and cap in an install root on PATH";
            return Check::warn("tools", detail, fix);
        };
        return match inspect_install_root(&path_root) {
            Ok(missing) => {
                let root_shown = path_root.display();
                let detail = format!("hgl-ai on PATH; tree, cap ready ({root_shown})");
                tools_ready(detail, &missing)
            }
            Err(why) => {
                let detail = format!("hgl-ai on PATH ({cli_shown}): {why}");
                let fix = "install tree and cap with unit.toml under the hgl-ai install root";
                Check::warn("tools", detail, fix)
            }
        };
    }

    Check::warn(
        "tools",
        "hgl-ai not found on PATH and HGL_AI_ROOT unset",
        "install hgl-ai, tree, and cap on PATH or set HGL_AI_ROOT",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::command::{EXIT_FAIL, EXIT_OK, EXIT_USAGE, exit_code_for, parse};
    use hgl_ai_kit::testing::player::Contracts;
    use hgl_ai_kit::way::Level;
    use serde_json::{Value, json};
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;

    crate::integration_items!("src_health.rs");

    struct StubRoles {
        env: Env,
        git: fn(Option<&OsStr>) -> std::result::Result<String, String>,
    }

    impl Command for StubRoles {
        fn unit(&self) -> &str {
            "roles"
        }

        fn version(&self) -> &str {
            env!("CARGO_PKG_VERSION")
        }

        fn checks(&self, ctx: &Ctx) -> Vec<Check> {
            let env = if ctx.env.is_empty() {
                &self.env
            } else {
                &ctx.env
            };
            checks_with(
                ctx.host_file.as_deref(),
                |key| env.get(OsStr::new(key)).cloned(),
                self.git,
            )
        }

        fn run(&self, ctx: &Ctx) -> Result<Done> {
            if let Some(done) = try_run(self, ctx) {
                return done;
            }
            panic!("unexpected command: {:?}", ctx.args);
        }
    }

    struct PanicReader;

    impl Read for PanicReader {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            panic!("stdin must not be read when rejecting health --request");
        }
    }

    fn make_executable(path: &Path) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, "").unwrap();
        let perms = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(path, perms).unwrap();
    }

    fn write_unit(root: &Path, name: &str, commands: &[&str], exec: bool) {
        let unit_dir = root.join("units").join(name);
        std::fs::create_dir_all(&unit_dir).unwrap();
        let cmds: Vec<String> = commands.iter().map(|c| format!("{c:?}")).collect();
        let toml = format!(
            "name = {name:?}\n\
             job = \"test\"\n\
             platforms = [\"linux-x86_64\"]\n\
             commands = [{}]\n",
            cmds.join(", ")
        );
        std::fs::write(unit_dir.join("unit.toml"), toml).unwrap();
        if exec {
            make_executable(&unit_binary(root, name));
        }
    }

    fn make_install_root(dir: &Path) -> (PathBuf, PathBuf) {
        make_named_install_root(dir, "root")
    }

    fn make_named_install_root(dir: &Path, label: &str) -> (PathBuf, PathBuf) {
        let root = dir.join(label);
        let bin_dir = root.join("bin");
        make_executable(&bin_dir.join("hgl-ai"));
        write_unit(&root, "tree", &["tree"], true);
        write_unit(&root, "cap", &["cap"], true);
        write_unit(&root, "builder", &["build", "builder"], true);
        write_unit(&root, "tester", &["test"], true);
        write_unit(&root, "forge", &["forge", "issues"], true);
        (root, bin_dir)
    }

    fn call(cmd: &dyn Command, args: &[&str], stdin: &str) -> (i32, String, String) {
        let args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        let mut r = stdin.as_bytes();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_args(cmd, &args, parse, &mut r, &mut out, &mut err);
        let stdout = String::from_utf8(out).unwrap();
        let stderr = String::from_utf8(err).unwrap();
        (code, stdout, stderr)
    }

    fn assert_health_v1(value: &Value) {
        fn name(c: &Value) -> &str {
            c["name"].as_str().unwrap()
        }

        let mut contracts = Contracts::built().unwrap();
        let errors = contracts.check("health.v1", value);
        assert!(errors.is_empty(), "{errors:?}: {value}");
        assert_eq!(value["unit"], "roles");
        assert_eq!(value["version"], env!("CARGO_PKG_VERSION"));
        let checks = value["checks"].as_array().unwrap();
        let names: Vec<&str> = checks.iter().map(name).collect();
        assert_eq!(names, ["git", "settings", "tools"]);
    }

    fn ctx(args: &[&str]) -> Ctx {
        Ctx {
            args: args.iter().map(|s| (*s).to_owned()).collect(),
            ..Ctx::default()
        }
    }

    #[test]
    fn health_matches_with_or_without_roles_prefix_and_validates_schema() {
        let dir = tempfile::tempdir().unwrap();
        let (root, bin_dir) = make_install_root(dir.path());
        let host = dir.path().join("host.toml");
        std::fs::write(&host, "[roles]\nturn_gib = 24\n").unwrap();

        let env: Env = [
            (OsString::from("HGL_AI_HOST_FILE"), host.into()),
            (OsString::from("HGL_AI_ROOT"), root.into()),
            (OsString::from("PATH"), bin_dir.into()),
        ]
        .into();
        let stub = StubRoles {
            env,
            git: |_| Ok("git version 2.47.0".into()),
        };

        let direct = stub.run(&ctx(&["health"])).unwrap();
        let grouped = stub.run(&ctx(&["roles", "health"])).unwrap();
        assert_eq!(grouped, direct);
        assert_health_v1(&direct.value);
        let header = format!("roles {}\n", env!("CARGO_PKG_VERSION"));
        assert!(direct.text.starts_with(&header), "{}", direct.text);
        assert!(direct.text.contains("ok   git: git version 2.47.0"));
        assert!(direct.text.contains("turn_gib=24"));
        assert!(direct.text.contains("ok   tools: HGL_AI_ROOT"));

        let bare_json = call(&stub, &["health", "--json"], "");
        let grouped_json = call(&stub, &["roles", "health", "--json"], "");
        assert_eq!(grouped_json, bare_json);
        assert_eq!(bare_json.0, EXIT_OK);
        assert!(bare_json.2.is_empty(), "{}", bare_json.2);
        let parsed: Value = serde_json::from_str(&bare_json.1).unwrap();
        assert_health_v1(&parsed);
        let items = parsed["checks"].as_array().unwrap();
        assert!(items.iter().all(|c| c["level"] == "ok"), "{parsed}");

        let bare_text = call(&stub, &["health"], "");
        let grouped_text = call(&stub, &["roles", "health"], "");
        assert_eq!(grouped_text, bare_text);
        assert_eq!(bare_text.0, EXIT_OK);
        assert_eq!(bare_text.1, format!("{}\n", direct.text));
        assert!(bare_text.2.is_empty(), "{}", bare_text.2);
    }

    #[test]
    fn health_exits_one_when_any_check_fails() {
        let dir = tempfile::tempdir().unwrap();
        let (root, bin_dir) = make_install_root(dir.path());
        let host = dir.path().join("host.toml");
        std::fs::write(&host, "[roles]\n").unwrap();

        let env: Env = [
            (OsString::from("HGL_AI_HOST_FILE"), host.clone().into()),
            (OsString::from("HGL_AI_ROOT"), root.into()),
            (OsString::from("PATH"), bin_dir.clone().into()),
        ]
        .into();

        // Failing git check fails both `health` and `roles health` identically.
        let bad_git = StubRoles {
            env,
            git: |_| Err("cannot run git: not found".into()),
        };
        let bare_json = call(&bad_git, &["health", "--json"], "");
        let grouped_json = call(&bad_git, &["roles", "health", "--json"], "");
        assert_eq!(grouped_json, bare_json);
        assert_eq!(bare_json.0, EXIT_FAIL);
        assert!(bare_json.2.contains("a check failed"), "{}", bare_json.2);
        let parsed: Value = serde_json::from_str(&bare_json.1).unwrap();
        assert_health_v1(&parsed);
        assert_eq!(parsed["checks"][0]["level"], "fail");
        assert!(parsed["checks"][0]["fix"].is_string());
        assert_eq!(parsed["checks"][1]["level"], "ok");
        assert_eq!(parsed["checks"][2]["level"], "ok");

        let bare_text = call(&bad_git, &["health"], "");
        let grouped_text = call(&bad_git, &["roles", "health"], "");
        assert_eq!(grouped_text, bare_text);
        assert_eq!(bare_text.0, EXIT_FAIL);
        assert!(bare_text.1.contains("FAIL git:"), "{}", bare_text.1);
        assert!(bare_text.1.contains("; fix: "), "{}", bare_text.1);

        // Failing settings via `--host-file` exits 1.
        let bad_host = dir.path().join("bad.toml");
        std::fs::write(&bad_host, "[roles]\nturn_gib = 1\n").unwrap();
        let bad_host_arg = bad_host.to_str().unwrap();
        let ok_git = StubRoles {
            env: [(OsString::from("PATH"), bin_dir.into())].into(),
            git: |_| Ok("git version 2.47.0".into()),
        };
        let args = ["roles", "health", "--host-file", bad_host_arg, "--json"];
        let (code, out, err) = call(&ok_git, &args, "");
        assert_eq!(code, EXIT_FAIL);
        assert!(err.contains("a check failed"), "{err}");
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_health_v1(&parsed);
        assert_eq!(parsed["checks"][0]["level"], "ok");
        assert_eq!(parsed["checks"][1]["level"], "fail");

        // Failing tools via invalid HGL_AI_ROOT exits 1.
        let missing_root = dir.path().join("no-such-root");
        let bad_tools = StubRoles {
            env: [
                (OsString::from("HGL_AI_HOST_FILE"), host.into()),
                (OsString::from("HGL_AI_ROOT"), missing_root.into()),
            ]
            .into(),
            git: |_| Ok("git version 2.47.0".into()),
        };
        let (code, out, _) = call(&bad_tools, &["roles", "health", "--json"], "");
        assert_eq!(code, EXIT_FAIL);
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_health_v1(&parsed);
        assert_eq!(parsed["checks"][2]["level"], "fail");
    }

    #[test]
    fn health_rejects_extra_args_and_request_with_usage() {
        let stub = StubRoles {
            env: Env::new(),
            git: |_| Ok("git version 2.47.0".into()),
        };

        for args in [
            &["health", "extra"][..],
            &["roles", "health", "extra"][..],
            &["roles", "health", "--prepared-v1"][..],
            &["health", "--unknown"][..],
            &["roles", "health", "--unknown"][..],
            &["health", "--json=true"][..],
            &["roles", "health", "--json=true"][..],
        ] {
            let err = stub.run(&ctx(args)).unwrap_err();
            assert_eq!(exit_code_for(&err), EXIT_USAGE, "{args:?}: {err:#}");
            assert!(err.to_string().contains(USAGE), "{err}");

            let (code, out, stderr) = call(&stub, args, "");
            assert_eq!((code, out.as_str()), (EXIT_USAGE, ""), "{args:?}");
            assert!(stderr.contains(USAGE), "{stderr}");
        }

        for args in [&["health"][..], &["roles", "health"][..]] {
            let req = Ctx {
                args: args.iter().map(|s| (*s).to_owned()).collect(),
                request: Some(json!({})),
                ..Ctx::default()
            };
            let err = stub.run(&req).unwrap_err();
            assert_eq!(exit_code_for(&err), EXIT_USAGE, "{args:?}: {err:#}");
            assert!(err.to_string().contains("takes no --request"), "{err}");
        }

        // Reject `--request` before opening files or reading stdin.
        for args in [
            &["health", "--request", "-"][..],
            &["roles", "health", "--request", "-"][..],
            &["health", "--request=-", "--json"][..],
            &["roles", "health", "--request", "missing.json"][..],
            &["--request", "missing.json", "health"][..],
            &["health", "--request"][..],
            &["roles", "health", "--request"][..],
        ] {
            let v: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
            let mut r = PanicReader;
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = run_args(&stub, &v, parse, &mut r, &mut out, &mut err);
            let out = String::from_utf8(out).unwrap();
            let err = String::from_utf8(err).unwrap();
            assert_eq!((code, out.as_str()), (EXIT_USAGE, ""), "{args:?}");
            assert!(err.contains("takes no --request"), "{args:?}: {err}");
        }

        for args in [
            &["health", "--host-file"][..],
            &["roles", "health", "--host-file"][..],
        ] {
            let (code, out, err) = call(&stub, args, "");
            assert_eq!((code, out.as_str()), (EXIT_USAGE, ""), "{args:?}");
            assert!(err.contains("--host-file needs a file"), "{args:?}: {err}");
        }
    }

    #[tokio::test]
    async fn parse_git_version_validates_output_and_bounds_pipes() {
        let linux = b"git version 2.47.0\n";
        assert_eq!(
            parse_git_version(true, Some(0), linux, b""),
            Ok("git version 2.47.0".into())
        );
        let apple = b"git version 2.39.5 (Apple Git-154)\n";
        assert_eq!(
            parse_git_version(true, Some(0), apple, b""),
            Ok("git version 2.39.5 (Apple Git-154)".into())
        );
        for bad in [
            &b""[..],
            &b"git unavailable\n"[..],
            &b"git version\n"[..],
            &b"git version unknown\n"[..],
            &b"git version 2\n"[..],
        ] {
            let res = parse_git_version(true, Some(0), bad, b"");
            assert!(res.is_err(), "{bad:?}");
        }
        let stderr = b"not found\nextra";
        let err = parse_git_version(false, Some(127), b"", stderr).unwrap_err();
        assert!(err.contains("exit 127"), "{err}");
        assert!(err.contains("not found"), "{err}");
        let sig = parse_git_version(false, None, b"", b"").unwrap_err();
        assert!(sig.contains("signal"), "{sig}");

        // Pipe capture caps retained bytes at GIT_OUTPUT_LIMIT.
        let noisy = vec![b'x'; (GIT_OUTPUT_LIMIT as usize) * 3];
        let capped = crate::child::Prefix::Bytes(GIT_OUTPUT_LIMIT)
            .read(noisy.as_slice())
            .await
            .unwrap();
        assert_eq!(capped.len(), GIT_OUTPUT_LIMIT as usize);
    }

    #[test]
    fn settings_check_covers_defaults_overrides_missing_and_invalid() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let file = dir.path().join("host.toml");
        let env_with = |pairs: &[(&str, &Path)]| {
            let map: Env = pairs
                .iter()
                .map(|(k, v)| (OsString::from(k), v.as_os_str().to_owned()))
                .collect();
            move |key: &str| map.get(OsStr::new(key)).cloned()
        };

        // Missing default host file reports all active defaults without truncation or writes.
        let pairs = [("HOME", dir.path()), ("XDG_STATE_HOME", state.as_path())];
        let missing_default = sanitize_check(check_settings_from(None, env_with(&pairs)));
        assert_eq!(missing_default.level, Level::Ok);
        let d = &missing_default.detail;
        for expected in [
            "run_grace=15s",
            "run_kill_wait=5s",
            "prepare_answer=600s",
            "state_sweep=86400s",
            "forge_answer=600s",
            "child_grace=5s",
            "child_kill_wait=5s",
            "bridge_answer=60s",
            "relay_answer=75s",
            "checkout_git=300s",
            "checkout_git_retry=2s",
            "record_answer=60s",
            "help_answer=10s",
            "bundle_least=4",
            "bundle_most=8",
            "comment_bytes=65536",
            "since_bytes=32768",
            "run_poll_ms=50",
            "git_busy_tries=200",
            "diagnostic_bytes=300",
            "turn_gib=16",
            "cargo_build_jobs=4",
            "rust_test_threads=4",
            "record_bytes=24576",
            "skill_bytes=4096",
            "ask_words=150",
            "merge_main=true",
            "clone_url=unset",
            "record_repos=none",
        ] {
            assert!(d.contains(expected), "missing {expected}: {d}");
        }
        assert!(!state.exists(), "health must not create state_dir");

        // Unresolvable default host file warns and reports defaults.
        let no_home = check_settings_from(None, |_| None);
        assert_eq!(no_home.level, Level::Warn);
        assert!(no_home.fix.is_some());
        assert!(no_home.detail.contains("run_grace=15s"));
        assert!(no_home.detail.contains("turn_gib=16"));

        // Explicit missing `--host-file` warns and reports active defaults.
        let missing_explicit = check_settings_from(Some(&file), |_| None);
        assert_eq!(missing_explicit.level, Level::Warn);
        assert!(missing_explicit.fix.is_some());
        assert!(missing_explicit.detail.contains("host file not found"));
        assert!(missing_explicit.detail.contains("git_busy_tries=200"));

        // Valid `[roles]` overrides report active values without raw `clone_url`.
        std::fs::write(
            &file,
            "[roles]\n\
             turn_gib = 32\n\
             merge_main = false\n\
             run_grace = \"2m\"\n\
             ask_words = 80\n\
             clone_url = \"https://secret-host.invalid/{repo}.git\"\n\
             record_repos = [\"demo\", \"rules\"]\n",
        )
        .unwrap();
        let valid = sanitize_check(check_settings_from(Some(&file), |_| None));
        assert_eq!(valid.level, Level::Ok);
        assert!(valid.fix.is_none());
        let d = &valid.detail;
        for expected in [
            "run_grace=120s",
            "forge_answer=600s",
            "git_busy_tries=200",
            "turn_gib=32",
            "ask_words=80",
            "merge_main=false",
            "clone_url=set",
            "record_repos=demo,rules",
        ] {
            assert!(d.contains(expected), "missing {expected}: {d}");
        }
        assert!(!d.contains("secret-host.invalid"), "raw clone_url: {d}");

        // Large record_repos list reports whole names, omitted count, and total without
        // truncating other tuning values or cutting mid-name.
        let many_repos: Vec<String> = (0..20)
            .map(|i| format!("repo-{i:02}-{}", "a".repeat(42)))
            .collect();
        let listed: Vec<String> = many_repos.iter().map(|r| format!("{r:?}")).collect();
        let body = format!("[roles]\nrecord_repos = [{}]\n", listed.join(", "));
        std::fs::write(&file, body).unwrap();
        let wide = sanitize_check(check_settings_from(Some(&file), |_| None));
        assert_eq!(wide.level, Level::Ok);
        let d = &wide.detail;
        assert!(d.contains("run_grace=15s"), "{d}");
        assert!(d.contains("turn_gib=16"), "{d}");
        assert!(d.contains("merge_main=true"), "{d}");
        assert!(d.contains("clone_url=unset"), "{d}");
        assert!(d.contains(&many_repos[0]), "{d}");
        assert!(d.contains("(+17 more, 20 total)"), "{d}");
        assert!(!d.ends_with('…'), "should not truncate mid-detail: {d}");

        // Invalid `[roles]` settings fail without leaking secret-like values.
        for bad in [
            "[roles]\nrun_grace = \"s3cret-val\"\n",
            "[roles]\nturn_gib = 1\n",
            "[roles]\nbundle_least = 10\nbundle_most = 5\n",
            "[roles]\nclone_url = \"https://s3cret-val.invalid/fixed\"\n",
            "[roles]\nunknown_key = \"s3cret-val\"\n",
            "[roles\nbroken = \"s3cret-val\"\n",
            "roles = 1\n",
        ] {
            std::fs::write(&file, bad).unwrap();
            let check = sanitize_check(check_settings_from(Some(&file), |_| None));
            let d = &check.detail;
            assert_eq!(check.level, Level::Fail, "{bad}: {check:?}");
            assert!(check.fix.is_some(), "{bad}");
            assert!(!d.contains("s3cret-val"), "{bad}: {d}");
            assert!(!d.contains('\n'), "{bad}: {d}");
        }

        std::fs::write(
            &file,
            "[tree]\nclone_url = 'https://s3cret-val.invalid/fixed'\n",
        )
        .unwrap();
        let inherited = check_settings_from(Some(&file), |_| None);
        assert_eq!(inherited.level, Level::Fail);
        assert_eq!(
            inherited.fix.as_deref(),
            Some("correct clone_url in [tree] of the host file")
        );
        assert!(!inherited.detail.contains("s3cret-val"));

        // FIFO path fails without blocking.
        let fifo = dir.path().join("host.fifo");
        let c_fifo = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: c_fifo is a valid NUL-terminated path for mkfifo.
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
        let fifo_check = check_settings_from(Some(&fifo), |_| None);
        assert_eq!(fifo_check.level, Level::Fail);

        // Control characters in host file path are escaped onto a single line.
        let forged = dir.path().join("host\nFAIL git: forged\x1b[31m.toml");
        std::fs::write(&forged, "[roles]\n").unwrap();
        let escaped = sanitize_check(check_settings_from(Some(&forged), |_| None));
        assert_eq!(escaped.level, Level::Ok);
        assert!(!escaped.detail.contains('\n'), "{}", escaped.detail);
        assert!(!escaped.detail.contains('\x1b'), "{}", escaped.detail);
    }

    #[test]
    fn tools_check_covers_manifests_path_precedence_and_root_resolution() {
        let dir = tempfile::tempdir().unwrap();
        let (root, bin_dir) = make_install_root(dir.path());
        let env_one = |k: &str, v: &Path| {
            let map: Env = [(OsString::from(k), v.as_os_str().to_owned())].into();
            move |key: &str| map.get(OsStr::new(key)).cloned()
        };
        let env_two = |k1: &str, v1: &Path, k2: &str, v2: &Path| {
            let map: Env = [
                (OsString::from(k1), v1.as_os_str().to_owned()),
                (OsString::from(k2), v2.as_os_str().to_owned()),
            ]
            .into();
            move |key: &str| map.get(OsStr::new(key)).cloned()
        };

        // Configured HGL_AI_ROOT with tree/cap unit.toml + binaries, and matching PATH -> Ok.
        let env = env_two("HGL_AI_ROOT", &root, "PATH", &bin_dir);
        let ok = check_tools_from(env);
        assert_eq!(ok.level, Level::Ok, "{ok:?}");

        // Configured HGL_AI_ROOT with valid siblings, but PATH empty -> Warn.
        let no_path = check_tools_from(env_one("HGL_AI_ROOT", &root));
        assert_eq!(no_path.level, Level::Warn, "{no_path:?}");
        assert!(no_path.fix.is_some());

        // Configured HGL_AI_ROOT pointing at missing directory -> Fail.
        let absent = dir.path().join("absent-root");
        let bad_dir = check_tools_from(env_one("HGL_AI_ROOT", &absent));
        assert_eq!(bad_dir.level, Level::Fail, "{bad_dir:?}");

        // Removing units/cap/unit.toml from an otherwise complete install fails dispatch.
        let (no_m, no_m_bin) = make_named_install_root(dir.path(), "no-manifest");
        std::fs::remove_file(no_m.join("units/cap/unit.toml")).unwrap();
        let env = env_two("HGL_AI_ROOT", &no_m, "PATH", &no_m_bin);
        let missing_manifest = check_tools_from(env);
        assert_eq!(missing_manifest.level, Level::Fail, "{missing_manifest:?}");
        assert!(missing_manifest.detail.contains("cap"));
        assert!(missing_manifest.detail.contains("not registered"));

        // Same install inferred via PATH without HGL_AI_ROOT warns about missing registration.
        let inferred_no_manifest = check_tools_from(env_one("PATH", &no_m_bin));
        assert_eq!(inferred_no_manifest.level, Level::Warn);
        assert!(inferred_no_manifest.detail.contains("cap"));

        // Oversized (>1 MiB) unit.toml is rejected explicitly instead of parsing a prefix.
        let (big_root, big_bin) = make_named_install_root(dir.path(), "big-manifest");
        let cap_toml = big_root.join("units/cap/unit.toml");
        let mut padded = std::fs::read_to_string(&cap_toml).unwrap();
        let pad_line = format!("# {}\n", "p".repeat(1000));
        let reps = MAX_MANIFEST_BYTES / pad_line.len() + 1;
        padded.push_str(&pad_line.repeat(reps));
        padded.push_str("not valid toml = [\n");
        std::fs::write(&cap_toml, padded).unwrap();
        let env = env_two("HGL_AI_ROOT", &big_root, "PATH", &big_bin);
        let big_check = check_tools_from(env);
        assert_eq!(big_check.level, Level::Fail, "{big_check:?}");
        assert!(big_check.detail.contains("exceeds"), "{}", big_check.detail);
        let big_inferred = check_tools_from(env_one("PATH", &big_bin));
        assert_eq!(big_inferred.level, Level::Warn, "{big_inferred:?}");
        assert!(big_inferred.detail.contains("exceeds"));

        // Conflicting group registration (two units claiming `cap`) fails.
        let (dup_root, dup_bin) = make_named_install_root(dir.path(), "dup-group");
        write_unit(&dup_root, "extra", &["cap"], true);
        let env = env_two("HGL_AI_ROOT", &dup_root, "PATH", &dup_bin);
        let dup_check = check_tools_from(env);
        assert_eq!(dup_check.level, Level::Fail, "{dup_check:?}");
        assert!(dup_check.detail.contains("multiple units"));

        // Valid HGL_AI_ROOT must NOT mask a broken PATH install (roles drops HGL_AI_ROOT).
        let (broken_path, broken_bin) = make_named_install_root(dir.path(), "broken-path");
        std::fs::remove_file(unit_binary(&broken_path, "cap")).unwrap();
        let env = env_two("HGL_AI_ROOT", &root, "PATH", &broken_bin);
        let masked_check = check_tools_from(env);
        assert_eq!(masked_check.level, Level::Fail, "{masked_check:?}");
        assert!(masked_check.detail.contains("does not forward HGL_AI_ROOT"));
        assert!(masked_check.detail.contains("cap"));

        // Valid HGL_AI_ROOT and a different valid PATH install warns of mismatch.
        let (_, other_bin) = make_named_install_root(dir.path(), "other-root");
        let env = env_two("HGL_AI_ROOT", &root, "PATH", &other_bin);
        let diff_check = check_tools_from(env);
        assert_eq!(diff_check.level, Level::Warn, "{diff_check:?}");
        assert!(diff_check.detail.contains("differing from HGL_AI_ROOT"));

        // Non-executable tree binary fails as well.
        let (ne_root, ne_bin) = make_named_install_root(dir.path(), "non-exec");
        let tree_bin = unit_binary(&ne_root, "tree");
        let perms = std::fs::Permissions::from_mode(0o644);
        std::fs::set_permissions(&tree_bin, perms).unwrap();
        let env = env_two("HGL_AI_ROOT", &ne_root, "PATH", &ne_bin);
        let non_exec = check_tools_from(env);
        assert_eq!(non_exec.level, Level::Fail, "{non_exec:?}");
        assert!(non_exec.detail.contains("tree"), "{}", non_exec.detail);

        // Unset HGL_AI_ROOT with hgl-ai on PATH in full install root -> Ok.
        let inferred_ok = check_tools_from(env_one("PATH", &bin_dir));
        assert_eq!(inferred_ok.level, Level::Ok, "{inferred_ok:?}");
        assert!(inferred_ok.detail.contains("tree, cap ready"));

        // Unset HGL_AI_ROOT with standalone hgl-ai (no units/ dir) warns, never Ok.
        let standalone = dir.path().join("standalone/bin");
        make_executable(&standalone.join("hgl-ai"));
        let standalone_warn = check_tools_from(env_one("PATH", &standalone));
        assert_eq!(standalone_warn.level, Level::Warn, "{standalone_warn:?}");
        assert!(standalone_warn.detail.contains("missing tree, cap"));
        assert!(standalone_warn.fix.is_some());

        // Unset HGL_AI_ROOT and no hgl-ai on PATH -> Warn.
        let empty = check_tools_from(|_| None);
        assert_eq!(empty.level, Level::Warn, "{empty:?}");
        assert!(empty.fix.is_some());
    }

    #[test]
    fn tools_check_warns_with_the_names_of_the_missing_groups() {
        let dir = tempfile::tempdir().unwrap();
        for (unit, group) in [
            ("builder", "build"),
            ("tester", "test"),
            ("forge", "issues"),
        ] {
            let (root, bin) = make_named_install_root(dir.path(), unit);
            std::fs::remove_file(root.join("units").join(unit).join("unit.toml")).unwrap();
            for with_root in [true, false] {
                let check = check_tools_from(|key| match key {
                    "PATH" => Some(bin.clone().into()),
                    "HGL_AI_ROOT" if with_root => Some(root.clone().into()),
                    _ => None,
                });
                assert_eq!(check.level, Level::Warn, "{check:?}");
                let named = format!("; missing groups: {group}");
                assert!(check.detail.ends_with(&named), "{check:?}");
                assert!(check.fix.is_some());
            }
        }
        // The other diagnostics name them too.
        let (whole, _) = make_named_install_root(dir.path(), "whole");
        let (root, bin) = make_named_install_root(dir.path(), "lacks-test");
        std::fs::remove_file(unit_binary(&root, "tester")).unwrap();
        let check = |set: Option<&Path>, path: Option<&Path>| {
            let check = check_tools_from(|key| match key {
                "PATH" => path.map(|p| p.as_os_str().to_owned()),
                "HGL_AI_ROOT" => set.map(|p| p.as_os_str().to_owned()),
                _ => None,
            });
            (check.level, check.detail)
        };
        let named = |(level, detail): (Level, String), want: Level, part: &str| {
            assert_eq!(level, want, "{detail}");
            assert!(detail.contains(part), "{part}: {detail}");
            assert!(detail.contains("; missing groups: test"), "{detail}");
        };
        // Roles uses the install on PATH, so its groups count.
        named(
            check(Some(&whole), Some(&bin)),
            Level::Warn,
            "differing from",
        );
        named(check(Some(&root), None), Level::Warn, "not on PATH");
        std::fs::remove_file(root.join("bin/hgl-ai")).unwrap();
        named(check(Some(&root), None), Level::Warn, "not found");
        make_executable(&root.join("bin/hgl-ai"));
        std::fs::remove_file(unit_binary(&root, "cap")).unwrap();
        named(check(Some(&root), None), Level::Fail, "cap binary missing");
        named(check(None, Some(&bin)), Level::Warn, "cap binary missing");
        named(
            check(Some(&whole), Some(&bin)),
            Level::Fail,
            "cannot dispatch",
        );

        // A group that is registered without its program does not answer.
        let (root, bin) = make_named_install_root(dir.path(), "no-programs");
        for unit in ["builder", "forge"] {
            std::fs::remove_file(unit_binary(&root, unit)).unwrap();
        }
        let check = check_tools_from(|key| (key == "PATH").then(|| bin.clone().into()));
        assert_eq!(check.level, Level::Warn, "{check:?}");
        assert!(
            check.detail.ends_with("; missing groups: build, issues"),
            "{check:?}"
        );
    }

    #[test]
    fn control_characters_in_git_error_are_escaped() {
        let msg = "bad git\nFAIL settings: forged\x1b[31m";
        let checks = checks_with(None, |_| None, |_| Err(msg.into()));
        let git = &checks[0];
        assert_eq!(git.name, "git");
        assert_eq!(git.level, Level::Fail);
        assert!(!git.detail.contains('\n'), "{}", git.detail);
        assert!(!git.detail.contains('\x1b'), "{}", git.detail);
    }
}
