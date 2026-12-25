//! Offline diagnostic health checks (`hgl-ai roles health [--json]`, `health.v1`).
//!
//! Checks local readiness for turn execution without contacting a hub or spawning turns:
//! - `git`: `git --version` succeeds with bounded output.
//! - `settings`: `[roles]` host-file settings parse cleanly and report active tuning values.
//! - `tools`: sibling `tree` / `cap` tools and `HGL_AI_ROOT` / `PATH` layout resolve.

use anyhow::Result;
use crate::limits::{self, Limits, SettingsInspect};
use crate::{Env, Git, TreeError, redact};
use hgl_ai_kit::command::{Command, Ctx, Done, Usage, WithValue, run_parsed};
use hgl_ai_kit::settings;
use hgl_ai_kit::way::{self, Check};
use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

pub const USAGE: &str = "usage: hgl-ai roles health [--json] [--host-file FILE]";
const DETAIL_MAX_BYTES: usize = 512;
const GIT_OUTPUT_LIMIT: u64 = 4096;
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
    checks_with(
        host_file,
        |key| env_var(env, key),
        |_| probe_git(path_override.as_deref()),
    )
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

fn probe_git(env_path: Option<&OsStr>) -> std::result::Result<String, String> {
    let git = Git::default();
    let vars: Vec<(&str, &OsStr)> = env_path.map(|p| ("PATH", p)).into_iter().collect();
    let args = [OsString::from("--version")];
    let out = git.read_env(Path::new("/"), &args, &vars, |reader| {
        let mut buf = Vec::new();
        reader.take(GIT_OUTPUT_LIMIT).read_to_end(&mut buf)?;
        Ok(String::from_utf8_lossy(&buf).into_owned())
    });
    match out {
        Ok(stdout) => {
            let version = stdout.lines().next().unwrap_or_default().trim();
            if version.is_empty() {
                Err("git --version produced no output".into())
            } else {
                Ok(version.to_owned())
            }
        }
        Err(TreeError::Git { code, stderr, .. }) => {
            let first = stderr.lines().next().unwrap_or_default().trim();
            let code_text = match code {
                Some(c) => format!("exit {c}"),
                None => "signal".to_owned(),
            };
            if first.is_empty() {
                Err(format!("git --version failed ({code_text})"))
            } else {
                Err(format!("git --version failed ({code_text}): {first}"))
            }
        }
        Err(TreeError::Io { source, .. }) => Err(format!("cannot run git: {source}")),
        Err(other) => Err(format!("cannot run git: {other}")),
    }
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
    if let Some(path) = host_file {
        let shown = path.display();
        return match limits::inspect_file(path) {
            SettingsInspect::Loaded(limits) => {
                let summary = limits.summary();
                Check::ok("settings", format!("{summary} ({shown})"))
            }
            SettingsInspect::Absent(limits) => {
                let summary = limits.summary();
                let detail = format!("host file not found at {shown}; defaults active: {summary}");
                let fix = "create the host file or check --host-file";
                Check::warn("settings", detail, fix)
            }
            SettingsInspect::Invalid(why) => Check::fail("settings", why, invalid_fix),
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
                    let detail = format!("defaults (no host file at {shown}); {summary}");
                    Check::ok("settings", detail)
                }
                SettingsInspect::Invalid(why) => Check::fail("settings", why, invalid_fix),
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

fn missing_siblings(root: &Path) -> Vec<&'static str> {
    SIBLING_UNITS
        .into_iter()
        .filter(|unit| !is_executable_file(&unit_binary(root, unit)))
        .collect()
}

pub(crate) fn check_tools_from(var: impl Fn(&str) -> Option<OsString>) -> Check {
    let path_var = var("PATH");
    let cli_on_path = find_on_path("hgl-ai", path_var.as_deref());
    let root_var = var("HGL_AI_ROOT")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);

    if let Some(root) = root_var {
        let shown = root.display();
        if !std::fs::metadata(&root).is_ok_and(|m| m.is_dir()) {
            let detail = format!("HGL_AI_ROOT ({shown}) is not an existing directory");
            let fix = "set HGL_AI_ROOT to a valid install root directory";
            return Check::fail("tools", detail, fix);
        }
        let missing = missing_siblings(&root);
        if !missing.is_empty() {
            let list = missing.join(", ");
            let detail = format!("HGL_AI_ROOT ({shown}): missing or non-executable: {list}");
            let fix = "install tree and cap under HGL_AI_ROOT or fix HGL_AI_ROOT";
            return Check::fail("tools", detail, fix);
        }
        if cli_on_path.is_some() {
            let detail = format!("HGL_AI_ROOT ({shown}): tree, cap ready; hgl-ai on PATH");
            return Check::ok("tools", detail);
        }
        let cli_in_root = root
            .join("bin")
            .join(format!("hgl-ai{}", std::env::consts::EXE_SUFFIX));
        if is_executable_file(&cli_in_root) {
            let detail = format!("HGL_AI_ROOT ({shown}): tree, cap ready, hgl-ai not on PATH");
            let fix = "add HGL_AI_ROOT/bin to PATH";
            return Check::warn("tools", detail, fix);
        }
        let detail = format!("HGL_AI_ROOT ({shown}): tree, cap ready, hgl-ai not found");
        let fix = "install hgl-ai on PATH";
        return Check::warn("tools", detail, fix);
    }

    if let Some(cli_path) = cli_on_path {
        let p = &cli_path;
        let resolved = p.canonicalize().unwrap_or_else(|_| p.clone());
        let inferred = resolved.parent().and_then(Path::parent);
        if let Some(root) = inferred
            && root.join("units").is_dir()
        {
            let missing = missing_siblings(root);
            if missing.is_empty() {
                let detail = format!("hgl-ai on PATH; tree, cap ready ({})", root.display());
                return Check::ok("tools", detail);
            }
            let list = missing.join(", ");
            let detail = format!(
                "hgl-ai on PATH, missing sibling unit(s) under {}: {list}",
                root.display()
            );
            let fix = "install tree and cap under the install root or set HGL_AI_ROOT";
            return Check::warn("tools", detail, fix);
        }
        let has_tree = find_on_path("hgl-ai-tree", path_var.as_deref()).is_some();
        let has_cap = find_on_path("hgl-ai-cap", path_var.as_deref()).is_some();
        if has_tree && has_cap {
            let detail = "hgl-ai, hgl-ai-tree, hgl-ai-cap on PATH (HGL_AI_ROOT unset)";
            return Check::ok("tools", detail);
        }
        let detail = format!("hgl-ai on PATH ({}); HGL_AI_ROOT unset", cli_path.display());
        return Check::ok("tools", detail);
    }

    let has_tree = find_on_path("hgl-ai-tree", path_var.as_deref()).is_some();
    let has_cap = find_on_path("hgl-ai-cap", path_var.as_deref()).is_some();
    if has_tree && has_cap {
        let detail = "hgl-ai not on PATH (hgl-ai-tree and hgl-ai-cap found; HGL_AI_ROOT unset)";
        let fix = "install hgl-ai on PATH or set HGL_AI_ROOT";
        return Check::warn("tools", detail, fix);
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

    fn make_install_root(dir: &Path) -> (PathBuf, PathBuf) {
        let root = dir.join("root");
        let bin_dir = root.join("bin");
        make_executable(&bin_dir.join("hgl-ai"));
        make_executable(&unit_binary(&root, "tree"));
        make_executable(&unit_binary(&root, "cap"));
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
        assert!(direct.text.contains("ok   settings: turn_gib=24"));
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

        // Missing default host file reports defaults and does not touch state_dir.
        let pairs = [("HOME", dir.path()), ("XDG_STATE_HOME", state.as_path())];
        let missing_default = check_settings_from(None, env_with(&pairs));
        assert_eq!(missing_default.level, Level::Ok);
        assert!(missing_default.detail.contains("turn_gib=16"));
        assert!(missing_default.detail.contains("merge_main=true"));
        assert!(missing_default.detail.contains("forge_answer=600s"));
        assert!(missing_default.detail.contains("clone_url=unset"));
        assert!(!state.exists(), "health must not create state_dir");

        // Unresolvable default host file warns and reports defaults.
        let no_home = check_settings_from(None, |_| None);
        assert_eq!(no_home.level, Level::Warn);
        assert!(no_home.fix.is_some());
        assert!(no_home.detail.contains("turn_gib=16"));

        // Explicit missing `--host-file` warns and reports active defaults.
        let missing_explicit = check_settings_from(Some(&file), |_| None);
        assert_eq!(missing_explicit.level, Level::Warn);
        assert!(missing_explicit.fix.is_some());
        assert!(missing_explicit.detail.contains("host file not found"));
        assert!(missing_explicit.detail.contains("turn_gib=16"));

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
        let valid = check_settings_from(Some(&file), |_| None);
        assert_eq!(valid.level, Level::Ok);
        assert!(valid.fix.is_none());
        let d = &valid.detail;
        for expected in [
            "turn_gib=32",
            "merge_main=false",
            "forge_answer=600s",
            "clone_url=set",
            "ask_words=80",
            "record_repos=demo,rules",
            "run_grace=120s",
        ] {
            assert!(d.contains(expected), "missing {expected}: {d}");
        }
        assert!(!d.contains("secret-host.invalid"), "raw clone_url: {d}");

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
    fn tools_check_covers_hgl_ai_root_and_path_resolution() {
        let dir = tempfile::tempdir().unwrap();
        let (root, bin_dir) = make_install_root(dir.path());
        let env_map = |pairs: &[(&str, &Path)]| {
            let map: Env = pairs
                .iter()
                .map(|(k, v)| (OsString::from(k), v.as_os_str().to_owned()))
                .collect();
            move |key: &str| map.get(OsStr::new(key)).cloned()
        };
        let env_one = |k: &str, v: &Path| {
            let map: Env = [(OsString::from(k), v.as_os_str().to_owned())].into();
            move |key: &str| map.get(OsStr::new(key)).cloned()
        };

        // Configured HGL_AI_ROOT with tree, cap, and hgl-ai on PATH -> Ok.
        let both = [("HGL_AI_ROOT", root.as_path()), ("PATH", bin_dir.as_path())];
        let ok = check_tools_from(env_map(&both));
        assert_eq!(ok.level, Level::Ok, "{ok:?}");

        // Configured HGL_AI_ROOT with tree, cap, and bin/hgl-ai, but PATH empty -> Warn.
        let no_path = check_tools_from(env_one("HGL_AI_ROOT", &root));
        assert_eq!(no_path.level, Level::Warn, "{no_path:?}");
        assert!(no_path.fix.is_some());

        // Configured HGL_AI_ROOT pointing at missing directory -> Fail.
        let absent = dir.path().join("absent-root");
        let bad_dir = check_tools_from(env_one("HGL_AI_ROOT", &absent));
        assert_eq!(bad_dir.level, Level::Fail, "{bad_dir:?}");

        // Configured HGL_AI_ROOT missing cap or non-executable tree -> Fail.
        let partial = dir.path().join("partial-root");
        let tree_bin = unit_binary(&partial, "tree");
        make_executable(&tree_bin);
        let missing_cap = check_tools_from(env_one("HGL_AI_ROOT", &partial));
        assert_eq!(missing_cap.level, Level::Fail, "{missing_cap:?}");
        assert!(missing_cap.detail.contains("cap"), "{}", missing_cap.detail);

        // Non-executable tree binary fails as well.
        let perms = std::fs::Permissions::from_mode(0o644);
        std::fs::set_permissions(&tree_bin, perms).unwrap();
        let non_exec = check_tools_from(env_one("HGL_AI_ROOT", &partial));
        assert_eq!(non_exec.level, Level::Fail, "{non_exec:?}");
        assert!(non_exec.detail.contains("tree"), "{}", non_exec.detail);

        // Unset HGL_AI_ROOT with hgl-ai on PATH in full install root -> Ok.
        let inferred_ok = check_tools_from(env_one("PATH", &bin_dir));
        assert_eq!(inferred_ok.level, Level::Ok, "{inferred_ok:?}");
        assert!(inferred_ok.detail.contains("tree, cap ready"));

        // Unset HGL_AI_ROOT with hgl-ai on PATH in incomplete install root -> Warn.
        let partial_bin = partial.join("bin");
        make_executable(&partial_bin.join("hgl-ai"));
        let inferred_warn = check_tools_from(env_one("PATH", &partial_bin));
        assert_eq!(inferred_warn.level, Level::Warn, "{inferred_warn:?}");

        // Unset HGL_AI_ROOT with standalone hgl-ai on PATH -> Ok.
        let standalone = dir.path().join("standalone");
        make_executable(&standalone.join("hgl-ai"));
        let standalone_ok = check_tools_from(env_one("PATH", &standalone));
        assert_eq!(standalone_ok.level, Level::Ok, "{standalone_ok:?}");

        // Unset HGL_AI_ROOT and no hgl-ai on PATH -> Warn.
        let empty = check_tools_from(|_| None);
        assert_eq!(empty.level, Level::Warn, "{empty:?}");
        assert!(empty.fix.is_some());
    }

    #[test]
    fn control_characters_in_git_error_are_escaped() {
        let git_probe = |_| Err("bad git\nFAIL settings: forged\x1b[31m".into());
        let checks = checks_with(None, |_| None, git_probe);
        let git = &checks[0];
        assert_eq!(git.name, "git");
        assert_eq!(git.level, Level::Fail);
        assert!(!git.detail.contains('\n'), "{}", git.detail);
        assert!(!git.detail.contains('\x1b'), "{}", git.detail);
    }
}
