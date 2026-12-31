//! Offline diagnostic health checks (`hgl-ai deploy health [--json]`, `health.v1`).

use crate::{Options, files, local, proto::HostKeys};
use anyhow::Result;
use hgl_ai_kit::{
    Check,
    command::{Command, Ctx, Done, Usage, WithValue, run_parsed},
    hub::cred::Credential,
    way,
};
use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

pub const USAGE: &str = "usage: hgl-ai deploy health [--json] [--host-file FILE]";

/// Check raw CLI arguments for `health` usage errors (extra arguments or `--request`)
/// before `hgl_ai_kit::command::parse` reads and decodes any request payload, so
/// malformed JSON or an open stdin still returns `Usage` (exit 2) without blocking.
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
        ["deploy", "health", rest @ ..] | ["health", rest @ ..] => rest,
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
        let msg = format!("deploy health takes no --request; {USAGE}");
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

/// Whether `args` invokes `deploy health` (with or without extra arguments).
pub fn is_health_args(args: &[String]) -> bool {
    args.len() >= 2 && args[0] == "deploy" && args[1] == "health"
}

/// Handle `deploy health` offline before connecting to the hub.
pub fn try_run(cmd: &dyn Command, ctx: &Ctx) -> Option<Result<Done>> {
    if !is_health_args(&ctx.args) {
        return None;
    }
    Some(run_health(cmd, ctx))
}

fn run_health(cmd: &dyn Command, ctx: &Ctx) -> Result<Done> {
    if ctx.args.len() > 2 {
        return Err(Usage(format!("unexpected argument {:?}; {USAGE}", ctx.args[2])).into());
    }
    if ctx.request.is_some() {
        return Err(Usage(format!("deploy health takes no --request; {USAGE}")).into());
    }
    let checks = cmd.checks(ctx);
    let value = way::health(cmd.unit(), cmd.version(), &checks);
    let lines: Vec<String> = checks.iter().map(Check::line).collect();
    let text = format!("{} {}\n{}", cmd.unit(), cmd.version(), lines.join("\n"));
    if way::any_fail(&checks) {
        let err = WithValue::new(anyhow::anyhow!("a check failed"), value).text(text);
        return Err(err.into());
    }
    Ok(Done::new(value, text))
}

/// Offline host readiness checks for `hgl-ai-deploy health` and `hgl-ai deploy health`.
pub fn checks(ctx: &Ctx) -> Vec<Check> {
    let path = match ctx.host_file() {
        Ok(path) => path,
        Err(error) => {
            return vec![Check::fail(
                "settings",
                sanitize(&format!("{error:#}")),
                "set HGL_AI_HOST_FILE or pass --host-file",
            )];
        }
    };
    let (options, explicit_taken, explicit_installer) = match Options::load_checked(&path) {
        Ok(loaded) => loaded,
        Err(error) => {
            return vec![Check::fail(
                "settings",
                sanitize(&format!("{error:#}")),
                "correct [deploy] in the host file",
            )];
        }
    };
    checks_for(&options, explicit_taken, explicit_installer)
}

fn checks_for(options: &Options, explicit_taken: bool, explicit_installer: bool) -> Vec<Check> {
    let mut out = vec![
        check_settings(options),
        check_credential(&options.credential),
    ];
    if let Some(signer) = options.signer.as_deref() {
        out.push(check_signer(signer, &options.keys));
    }
    out.push(check_paths(options, explicit_taken, explicit_installer));
    out
}

fn sanitize(text: &str) -> String {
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

fn display_path(path: &Path) -> String {
    sanitize(&path.display().to_string())
}

fn check_access(path: &Path, amode: libc::c_int) -> std::io::Result<()> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::from(ErrorKind::InvalidInput))?;
    if unsafe { libc::access(c_path.as_ptr(), amode) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Verify `path` is a readable regular file without blocking on FIFOs or other special files.
fn open_regular_file(path: &Path) -> std::result::Result<File, String> {
    let shown = display_path(path);
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(error) => return Err(format!("cannot access {shown}: {error}")),
    };
    if !meta.is_file() {
        return Err(format!("{shown} is not a regular file"));
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| format!("cannot read {shown}: {e}"))?;
    let fmeta = match file.metadata() {
        Ok(meta) => meta,
        Err(error) => return Err(format!("cannot stat {shown}: {error}")),
    };
    if !fmeta.is_file() {
        return Err(format!("{shown} is not a regular file"));
    }
    if fmeta.permissions().mode() & 0o444 == 0 {
        return Err(format!("{shown} is not readable"));
    }
    Ok(file)
}

fn check_settings(options: &Options) -> Check {
    let mut missing = Vec::new();
    if options.host.trim().is_empty() {
        missing.push("host");
    }
    if options.repo.trim().is_empty() {
        missing.push("repo");
    }
    if options.hub.trim().is_empty() {
        missing.push("hub");
    }
    if !missing.is_empty() {
        let fields = missing.join(", ");
        return Check::fail(
            "settings",
            format!("empty [deploy] field(s): {fields}"),
            "set non-empty host, repo and hub in [deploy]",
        );
    }
    let host = sanitize(&options.host);
    let repo = sanitize(&options.repo);
    Check::ok("settings", format!("host {host}, repo {repo}"))
}

fn check_credential(path: &Path) -> Check {
    let fix = "set `credential` in [deploy] to a readable hub credential file";
    if path.as_os_str().is_empty() {
        return Check::fail("credential", "empty credential path", fix);
    }
    match open_regular_file(path) {
        Ok(_) => Check::ok("credential", "readable"),
        Err(detail) => Check::fail("credential", sanitize(&detail), fix),
    }
}

fn check_signer(path: &Path, keys: &HostKeys) -> Check {
    let fix = "set `signer` in [deploy] to a valid NKey credential file";
    if path.as_os_str().is_empty() {
        return Check::fail("signer", "empty signer path", fix);
    }
    let mut file = match open_regular_file(path) {
        Ok(file) => file,
        Err(detail) => return Check::fail("signer", sanitize(&detail), fix),
    };
    let shown = display_path(path);
    let mut text = String::new();
    if let Err(error) = file.read_to_string(&mut text) {
        let detail = sanitize(&format!("reading the hub credential {shown}: {error}"));
        return Check::fail("signer", detail, fix);
    }
    match Credential::parse(&text) {
        Ok(cred) => {
            let public = cred.public_key();
            let identity = sanitize(&cred.identity);
            if keys.install.contains(&public) && !keys.restart.contains(&public) {
                Check::ok("signer", format!("readable (identity {identity})"))
            } else {
                Check::warn(
                    "signer",
                    format!("identity {identity} is not authorized in keys.install"),
                    "list the signer public key in [deploy.keys].install and not in restart",
                )
            }
        }
        Err(error) => Check::fail("signer", sanitize(&format!("{shown}: {error}")), fix),
    }
}

fn check_dir(
    label: &str,
    path: &Path,
    must_be_absolute: bool,
    need_write: bool,
    failures: &mut Vec<String>,
) {
    if path.as_os_str().is_empty() {
        failures.push(format!("{label} is empty"));
        return;
    }
    let shown = display_path(path);
    if must_be_absolute && !path.is_absolute() {
        failures.push(format!("{label} ({shown}) must be an absolute path"));
        return;
    }
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_dir() => {
            if let Err(error) = std::fs::read_dir(path) {
                failures.push(format!("{label} ({shown}) not readable: {error}"));
            }
            if need_write {
                let mode = meta.permissions().mode();
                if mode & 0o222 == 0 {
                    failures.push(format!("{label} ({shown}) is not writable"));
                } else if let Err(error) = check_access(path, libc::W_OK | libc::X_OK) {
                    failures.push(format!("{label} ({shown}) not writable: {error}"));
                }
            }
        }
        Ok(_) => failures.push(format!("{label} ({shown}) is not a directory")),
        Err(error) => failures.push(format!("{label} ({shown}): {error}")),
    }
}

fn check_program(
    label: &str,
    path: &Path,
    must_be_absolute: bool,
    direct_exec: bool,
    failures: &mut Vec<String>,
) {
    if path.as_os_str().is_empty() {
        failures.push(format!("{label} is empty"));
        return;
    }
    let shown = display_path(path);
    if must_be_absolute && !path.is_absolute() {
        failures.push(format!("{label} ({shown}) must be an absolute path"));
        return;
    }
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_file() => {
            let mode = meta.permissions().mode();
            if mode & 0o111 == 0 {
                failures.push(format!("{label} ({shown}) is not executable"));
            } else if direct_exec && let Err(error) = check_access(path, libc::X_OK) {
                failures.push(format!("{label} ({shown}) not executable: {error}"));
            }
        }
        Ok(_) => failures.push(format!("{label} ({shown}) is not a file")),
        Err(error) => failures.push(format!("{label} ({shown}): {error}")),
    }
}

fn check_binary(label: &str, path: &Path, service: bool, failures: &mut Vec<String>) {
    if path.as_os_str().is_empty() {
        failures.push(format!("{label} is empty"));
        return;
    }
    let shown = display_path(path);
    if !path.is_absolute() {
        failures.push(format!("{label} ({shown}) must be an absolute path"));
        return;
    }
    let file = match open_regular_file(path) {
        Ok(file) => file,
        Err(why) => {
            failures.push(format!("{label}: {why}"));
            return;
        }
    };
    let meta = match file.metadata() {
        Ok(meta) => meta,
        Err(error) => {
            failures.push(format!("{label} ({shown}): {error}"));
            return;
        }
    };
    let mode = meta.permissions().mode();
    if mode & 0o111 == 0 {
        failures.push(format!("{label} ({shown}) is not executable"));
    } else if !service && let Err(error) = check_access(path, libc::X_OK) {
        failures.push(format!("{label} ({shown}) not executable: {error}"));
    }
}

fn check_lock(path: &Path, failures: &mut Vec<String>) {
    if path.as_os_str().is_empty() {
        failures.push("agent.lock is empty".into());
        return;
    }
    let shown = display_path(path);
    if !path.is_absolute() {
        failures.push(format!("agent.lock ({shown}) must be an absolute path"));
        return;
    }
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_file() => {
            if meta.permissions().mode() & 0o222 == 0 {
                failures.push(format!("agent.lock ({shown}) is not writable"));
            } else if let Err(error) = check_access(path, libc::W_OK) {
                failures.push(format!("agent.lock ({shown}) not writable: {error}"));
            }
        }
        Ok(_) => {
            failures.push(format!("agent.lock ({shown}) is not a file"));
            return;
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => {
            failures.push(format!("agent.lock ({shown}): {error}"));
            return;
        }
    }
    match path.parent().filter(|p| !p.as_os_str().is_empty()) {
        Some(parent) => match std::fs::metadata(parent) {
            Ok(meta) if meta.is_dir() => {
                if meta.permissions().mode() & 0o222 == 0 {
                    failures.push(format!("agent.lock ({shown}) parent is not writable"));
                } else if let Err(error) = check_access(parent, libc::W_OK | libc::X_OK) {
                    let msg = format!("agent.lock ({shown}) parent not writable: {error}");
                    failures.push(msg);
                }
            }
            Ok(_) => failures.push(format!("agent.lock ({shown}) parent is not a directory")),
            Err(error) => {
                failures.push(format!("agent.lock ({shown}) parent unavailable: {error}"));
            }
        },
        None => failures.push(format!("agent.lock ({shown}) has no parent directory")),
    }
}

fn check_taken(path: &Path, failures: &mut Vec<String>, warnings: &mut Vec<String>) {
    if path.as_os_str().is_empty() {
        failures.push("taken is empty".into());
        return;
    }
    let shown = display_path(path);
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_symlink() => {
            failures.push(format!("taken ({shown}) must not be a symlink"));
        }
        Ok(meta) if meta.is_dir() => match std::fs::read_dir(path) {
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::PermissionDenied => {
                warnings.push(format!("taken ({shown}) is not readable by this user"));
            }
            Err(error) => failures.push(format!("taken ({shown}) not readable: {error}")),
        },
        Ok(_) => failures.push(format!("taken ({shown}) is not a directory")),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            match path.parent().filter(|p| !p.as_os_str().is_empty()) {
                Some(parent) => match std::fs::metadata(parent) {
                    Ok(meta) if meta.is_dir() => {}
                    Ok(_) => failures.push(format!("taken ({shown}) parent is not a directory")),
                    Err(parent_error) => {
                        let msg = format!("taken ({shown}) parent unavailable: {parent_error}");
                        failures.push(msg);
                    }
                },
                None => failures.push(format!("taken ({shown}): {error}")),
            }
        }
        Err(error) => failures.push(format!("taken ({shown}): {error}")),
    }
}

fn check_agent_paths(agent: &local::Config, checked: &mut usize, failures: &mut Vec<String>) {
    *checked += 2;
    check_program("agent.reboot", &agent.reboot, true, false, failures);
    check_lock(&agent.lock, failures);
    for (unit, local) in &agent.units {
        *checked += 3;
        let helper = format!("agent.units.{unit}.helper");
        let stage = format!("agent.units.{unit}.stage");
        let binary = format!("agent.units.{unit}.binary");
        check_program(&helper, &local.helper, true, false, failures);
        check_dir(&stage, &local.stage, true, true, failures);
        check_binary(&binary, &local.binary, local.service, failures);
    }
    for (unit, program) in &agent.observed {
        *checked += 1;
        let binary = format!("agent.observed.{unit}.binary");
        check_program(&binary, &program.binary, true, true, failures);
        if agent.units.contains_key(unit) {
            failures.push(format!("agent.observed.{unit} is in agent.units too"));
        }
    }
}

fn check_paths(options: &Options, explicit_taken: bool, explicit_installer: bool) -> Check {
    let mut checked = 0;
    let mut failures = Vec::new();
    let mut warnings = Vec::new();

    if !options.manifests.as_os_str().is_empty() {
        checked += 1;
        let manifests = &options.manifests;
        check_dir("manifests", manifests, false, false, &mut failures);
    }
    if explicit_taken && let Some(taken) = options.taken.as_deref() {
        checked += 1;
        check_taken(taken, &mut failures, &mut warnings);
    }
    if !options.manifests.as_os_str().is_empty()
        && let Some(taken) = options.taken.as_deref()
        && !taken.as_os_str().is_empty()
        && let Err(error) = files::check_separate(taken, &options.manifests)
    {
        failures.push(format!("{error:#}"));
    }
    if explicit_installer && let Some(installer) = options.installer.as_deref() {
        checked += 1;
        check_program("installer", installer, true, true, &mut failures);
    }
    if let Some(agent) = &options.agent {
        check_agent_paths(agent, &mut checked, &mut failures);
    }

    if !failures.is_empty() {
        Check::fail(
            "paths",
            sanitize(&failures.join("; ")),
            "fix the configured paths in [deploy] of the host file",
        )
    } else if !warnings.is_empty() {
        Check::warn(
            "paths",
            sanitize(&warnings.join("; ")),
            "verify directory permissions for this login",
        )
    } else if checked == 0 {
        Check::ok("paths", "no local directories configured")
    } else {
        Check::ok("paths", format!("{checked} configured path(s) accessible"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Schemas;
    use hgl_ai_kit::command::{EXIT_FAIL, EXIT_OK, EXIT_USAGE, parse};
    use serde_json::{Value, json};
    use std::path::PathBuf;

    struct TestCli;

    impl Command for TestCli {
        fn unit(&self) -> &str {
            "deploy"
        }
        fn version(&self) -> &str {
            env!("CARGO_PKG_VERSION")
        }
        fn checks(&self, ctx: &Ctx) -> Vec<Check> {
            checks(ctx)
        }
        fn run(&self, ctx: &Ctx) -> Result<Done> {
            if let Some(done) = try_run(self, ctx) {
                return done;
            }
            panic!("health command must not reach hub dispatch: {:?}", ctx.args);
        }
    }

    struct PanicReader;

    impl Read for PanicReader {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            panic!("stdin must not be read when rejecting health --request");
        }
    }

    fn invoke(args: &[&str], stdin: &str) -> (i32, String, String) {
        let args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_args(
            &TestCli,
            &args,
            parse,
            &mut stdin.as_bytes(),
            &mut out,
            &mut err,
        );
        let out = String::from_utf8(out).unwrap();
        let err = String::from_utf8(err).unwrap();
        (code, out, err)
    }

    fn invoke_host(prefix: &[&str], host: &Path) -> (i32, String, String) {
        let mut args: Vec<&str> = prefix.to_vec();
        args.push("--host-file");
        args.push(host.to_str().unwrap());
        invoke(&args, "")
    }

    fn write_host(dir: &Path, value: &Value) -> PathBuf {
        let path = dir.join("host.toml");
        std::fs::write(&path, toml::to_string(value).unwrap()).unwrap();
        path
    }

    fn chmod(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn make_executable(path: &Path) {
        std::fs::write(path, "").unwrap();
        chmod(path, 0o755);
    }

    fn make_fifo(path: &Path) {
        let c_path = CString::new(path.as_os_str().as_bytes()).unwrap();
        let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
        let err = std::io::Error::last_os_error();
        assert_eq!(rc, 0, "mkfifo failed: {err}");
    }

    fn assert_health_v1(raw: &str) -> Value {
        let value: Value = serde_json::from_str(raw).unwrap();
        let schemas = Schemas::built().unwrap();
        schemas.check("health.v1", &value).unwrap();
        assert_eq!(value["unit"], "deploy");
        assert_eq!(value["version"], env!("CARGO_PKG_VERSION"));
        value
    }

    fn check_names(report: &Value) -> Vec<&str> {
        let mut names = Vec::new();
        for check in report["checks"].as_array().unwrap() {
            names.push(check["name"].as_str().unwrap());
        }
        names
    }

    fn check_by_name<'a>(report: &'a Value, name: &str) -> &'a Value {
        for check in report["checks"].as_array().unwrap() {
            if check["name"] == name {
                return check;
            }
        }
        panic!("missing check {name} in {report}");
    }

    #[test]
    fn healthy_minimal_and_full_config() {
        let dir = tempfile::tempdir().unwrap();
        let cred_path = dir.path().join("deploy.nk");
        let cred = Credential::generate("deploy").unwrap();
        std::fs::write(&cred_path, cred.render()).unwrap();

        let minimal_cfg = json!({
            "deploy": {
                "repo": "hgl-ai",
                "host": "demo",
                "hub": "nats://127.0.0.1:1",
                "credential": cred_path,
            }
        });
        let minimal = write_host(dir.path(), &minimal_cfg);

        let (c1, out1, err1) = invoke_host(&["health"], &minimal);
        let (c2, out2, err2) = invoke_host(&["deploy", "health"], &minimal);
        assert_eq!((c1, err1.as_str()), (EXIT_OK, ""));
        assert_eq!((c2, out2, err2), (c1, out1.clone(), err1));
        assert!(out1.starts_with(&format!("deploy {}\n", env!("CARGO_PKG_VERSION"))));
        assert!(out1.contains("ok   settings:"), "{out1}");
        assert!(out1.contains("ok   credential:"), "{out1}");
        assert!(out1.contains("ok   paths:"), "{out1}");
        assert!(!out1.contains("signer:"), "{out1}");

        let (jc1, jout1, jerr1) = invoke_host(&["health", "--json"], &minimal);
        let (jc2, jout2, jerr2) = invoke_host(&["deploy", "health", "--json"], &minimal);
        assert_eq!((jc1, jerr1.as_str()), (EXIT_OK, ""));
        assert_eq!((jc2, jout2, jerr2), (jc1, jout1.clone(), jerr1));
        let report = assert_health_v1(&jout1);
        assert_eq!(
            check_names(&report),
            vec!["settings", "credential", "paths"]
        );
        let checks = report["checks"].as_array().unwrap();
        assert!(checks.iter().all(|c| c["level"] == "ok"), "{report}");

        let signer_path = dir.path().join("signer.nk");
        let signer = Credential::generate("signer").unwrap();
        std::fs::write(&signer_path, signer.render()).unwrap();
        let manifests = dir.path().join("manifests");
        let taken = dir.path().join("manifests-taken");
        let stage = dir.path().join("stage");
        std::fs::create_dir_all(&manifests).unwrap();
        std::fs::create_dir_all(&stage).unwrap();
        let installer = dir.path().join("hgl-ai-install");
        let reboot = dir.path().join("hgl-ai-reboot");
        let helper = dir.path().join("hgl-ai-deploy-helper");
        let binary = dir.path().join("hgl-ai-deploy");
        let lock = dir.path().join("agent.lock");
        for file in [&installer, &reboot, &helper, &binary] {
            make_executable(file);
        }

        let full_cfg = json!({
            "deploy": {
                "repo": "hgl-ai",
                "host": "demo",
                "hub": "nats://127.0.0.1:1",
                "credential": cred_path,
                "signer": signer_path,
                "manifests": manifests,
                "taken": taken,
                "installer": installer,
                "keys": {
                    "install": [signer.public_key()],
                },
                "agent": {
                    "platform": "linux-x86_64",
                    "reboot": reboot,
                    "lock": lock,
                    "units": {
                        "deploy": {
                            "helper": helper,
                            "stage": stage,
                            "binary": binary,
                            "artifact": "hgl-ai-deploy",
                            "service": true,
                        }
                    }
                }
            }
        });
        let full = write_host(dir.path(), &full_cfg);

        let (fc1, fout1, ferr1) = invoke_host(&["health", "--json"], &full);
        let (fc2, fout2, ferr2) = invoke_host(&["deploy", "health", "--json"], &full);
        assert_eq!((fc1, ferr1.as_str()), (EXIT_OK, ""));
        assert_eq!((fc2, fout2, ferr2), (fc1, fout1.clone(), ferr1));
        let full_report = assert_health_v1(&fout1);
        let want = vec!["settings", "credential", "signer", "paths"];
        assert_eq!(check_names(&full_report), want);
        let full_checks = full_report["checks"].as_array().unwrap();
        assert!(
            full_checks.iter().all(|c| c["level"] == "ok"),
            "{full_report}"
        );
        // Read-only check: lazily created `taken` and `lock` must not be created.
        assert!(!taken.exists());
        assert!(!lock.exists());
    }

    #[test]
    fn bad_or_missing_deploy_settings() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.toml");
        for prefix in [
            &["health", "--json"][..],
            &["deploy", "health", "--json"][..],
        ] {
            let (code, out, err) = invoke_host(prefix, &missing);
            assert_eq!(code, EXIT_FAIL, "{prefix:?}");
            assert!(err.contains("a check failed"), "{err}");
            let report = assert_health_v1(&out);
            assert_eq!(check_by_name(&report, "settings")["level"], "fail");
        }

        let no_table = dir.path().join("no-table.toml");
        std::fs::write(&no_table, "[other]\nvalue = 1\n").unwrap();
        let (code, out, _) = invoke_host(&["deploy", "health", "--json"], &no_table);
        assert_eq!(code, EXIT_FAIL);
        let report = assert_health_v1(&out);
        assert_eq!(check_by_name(&report, "settings")["level"], "fail");

        let bad_toml = dir.path().join("bad.toml");
        std::fs::write(&bad_toml, "[deploy\nbroken").unwrap();
        let (code, out, _) = invoke_host(&["health", "--json"], &bad_toml);
        assert_eq!(code, EXIT_FAIL);
        let report = assert_health_v1(&out);
        assert_eq!(check_by_name(&report, "settings")["level"], "fail");

        let cred = dir.path().join("cred.nk");
        std::fs::write(&cred, "").unwrap();
        let blank_cfg = json!({
            "deploy": {
                "repo": " ",
                "host": "",
                "hub": "nats://127.0.0.1:1",
                "credential": cred,
            }
        });
        let blank_fields = write_host(dir.path(), &blank_cfg);
        let (code, out, _) = invoke_host(&["deploy", "health", "--json"], &blank_fields);
        assert_eq!(code, EXIT_FAIL);
        let report = assert_health_v1(&out);
        assert_eq!(check_by_name(&report, "settings")["level"], "fail");
    }

    #[test]
    fn missing_directory_and_fifo_credential() {
        let dir = tempfile::tempdir().unwrap();
        let missing_cred = dir.path().join("absent.nk");
        let cfg = json!({
            "deploy": {
                "repo": "hgl-ai",
                "host": "demo",
                "hub": "nats://127.0.0.1:1",
                "credential": missing_cred,
            }
        });
        let host = write_host(dir.path(), &cfg);
        for prefix in [
            &["health", "--json"][..],
            &["deploy", "health", "--json"][..],
        ] {
            let (code, out, _) = invoke_host(prefix, &host);
            assert_eq!(code, EXIT_FAIL, "{prefix:?}");
            let report = assert_health_v1(&out);
            assert_eq!(check_by_name(&report, "settings")["level"], "ok");
            assert_eq!(check_by_name(&report, "credential")["level"], "fail");
            assert_eq!(check_by_name(&report, "paths")["level"], "ok");
        }

        let dir_cred = dir.path().join("cred-dir");
        std::fs::create_dir(&dir_cred).unwrap();
        let dir_cfg = json!({
            "deploy": {
                "repo": "hgl-ai",
                "host": "demo",
                "hub": "nats://127.0.0.1:1",
                "credential": dir_cred,
            }
        });
        let host_dir = write_host(dir.path(), &dir_cfg);
        let (code, out, _) = invoke_host(&["deploy", "health", "--json"], &host_dir);
        assert_eq!(code, EXIT_FAIL);
        let report = assert_health_v1(&out);
        let cred_check = check_by_name(&report, "credential");
        assert_eq!(cred_check["level"], "fail");
        assert!(
            cred_check["detail"]
                .as_str()
                .unwrap()
                .contains("not a regular file")
        );

        let fifo_cred = dir.path().join("cred.fifo");
        make_fifo(&fifo_cred);
        let fifo_cfg = json!({
            "deploy": {
                "repo": "hgl-ai",
                "host": "demo",
                "hub": "nats://127.0.0.1:1",
                "credential": fifo_cred,
            }
        });
        let host_fifo = write_host(dir.path(), &fifo_cfg);
        let (code, out, _) = invoke_host(&["deploy", "health", "--json"], &host_fifo);
        assert_eq!(code, EXIT_FAIL);
        let report = assert_health_v1(&out);
        let fifo_check = check_by_name(&report, "credential");
        assert_eq!(fifo_check["level"], "fail");
        assert!(
            fifo_check["detail"]
                .as_str()
                .unwrap()
                .contains("not a regular file")
        );
    }

    #[test]
    fn bad_missing_fifo_and_unauthorized_signer_file() {
        let dir = tempfile::tempdir().unwrap();
        let cred = dir.path().join("cred.nk");
        let cred_text = Credential::generate("deploy").unwrap().render();
        std::fs::write(&cred, cred_text).unwrap();

        let missing_signer = dir.path().join("missing-signer.nk");
        let missing_cfg = json!({
            "deploy": {
                "repo": "hgl-ai",
                "host": "demo",
                "hub": "nats://127.0.0.1:1",
                "credential": cred,
                "signer": missing_signer,
            }
        });
        let host_missing = write_host(dir.path(), &missing_cfg);
        let (code, out, _) = invoke_host(&["deploy", "health", "--json"], &host_missing);
        assert_eq!(code, EXIT_FAIL);
        let report = assert_health_v1(&out);
        assert_eq!(check_by_name(&report, "signer")["level"], "fail");

        let fifo_signer = dir.path().join("signer.fifo");
        make_fifo(&fifo_signer);
        let fifo_cfg = json!({
            "deploy": {
                "repo": "hgl-ai",
                "host": "demo",
                "hub": "nats://127.0.0.1:1",
                "credential": cred,
                "signer": fifo_signer,
            }
        });
        let host_fifo = write_host(dir.path(), &fifo_cfg);
        let (code, out, _) = invoke_host(&["deploy", "health", "--json"], &host_fifo);
        assert_eq!(code, EXIT_FAIL);
        let report = assert_health_v1(&out);
        let fifo_check = check_by_name(&report, "signer");
        assert_eq!(fifo_check["level"], "fail");
        assert!(
            fifo_check["detail"]
                .as_str()
                .unwrap()
                .contains("not a regular file")
        );

        let bad_signer = dir.path().join("bad-signer.nk");
        let fake_secret = "SUSECRETVALUEFORTESTONLY";
        let bad_text = format!("user = \"signer\"\nseed = \"{fake_secret}\"\n");
        std::fs::write(&bad_signer, bad_text).unwrap();
        let bad_cfg = json!({
            "deploy": {
                "repo": "hgl-ai",
                "host": "demo",
                "hub": "nats://127.0.0.1:1",
                "credential": cred,
                "signer": bad_signer,
            }
        });
        let host_bad = write_host(dir.path(), &bad_cfg);
        let (code, out, err) = invoke_host(&["deploy", "health", "--json"], &host_bad);
        assert_eq!(code, EXIT_FAIL);
        assert!(!out.contains(fake_secret), "secret leaked in stdout: {out}");
        assert!(!err.contains(fake_secret), "secret leaked in stderr: {err}");
        let report = assert_health_v1(&out);
        assert_eq!(check_by_name(&report, "signer")["level"], "fail");

        let valid_signer = dir.path().join("valid-signer.nk");
        let signer = Credential::generate("signer").unwrap();
        let other = Credential::generate("other").unwrap();
        std::fs::write(&valid_signer, signer.render()).unwrap();
        let omitted_keys_cfg = json!({
            "deploy": {
                "repo": "hgl-ai",
                "host": "demo",
                "hub": "nats://127.0.0.1:1",
                "credential": cred,
                "signer": valid_signer,
            }
        });
        let host_omitted = write_host(dir.path(), &omitted_keys_cfg);
        let (code, out, err) = invoke_host(&["deploy", "health", "--json"], &host_omitted);
        assert_eq!((code, err.as_str()), (EXIT_OK, ""));
        let report = assert_health_v1(&out);
        assert_eq!(check_by_name(&report, "signer")["level"], "warn");

        let unlisted_cfg = json!({
            "deploy": {
                "repo": "hgl-ai",
                "host": "demo",
                "hub": "nats://127.0.0.1:1",
                "credential": cred,
                "signer": valid_signer,
                "keys": {
                    "install": [other.public_key()],
                },
            }
        });
        let host_unlisted = write_host(dir.path(), &unlisted_cfg);
        let (code, out, err) = invoke_host(&["deploy", "health", "--json"], &host_unlisted);
        assert_eq!((code, err.as_str()), (EXIT_OK, ""));
        let report = assert_health_v1(&out);
        assert_eq!(check_by_name(&report, "signer")["level"], "warn");

        // Preserve Credential::read semantics for valid signer files larger than 64 KiB.
        let large_signer = dir.path().join("large-signer.nk");
        let large_text = format!("{}# {}\n", signer.render(), "a".repeat(70 * 1024));
        std::fs::write(&large_signer, large_text).unwrap();
        let large_cfg = json!({
            "deploy": {
                "repo": "hgl-ai",
                "host": "demo",
                "hub": "nats://127.0.0.1:1",
                "credential": cred,
                "signer": large_signer,
                "keys": {
                    "install": [signer.public_key()],
                },
            }
        });
        let host_large = write_host(dir.path(), &large_cfg);
        let (code, out, err) = invoke_host(&["deploy", "health", "--json"], &host_large);
        assert_eq!((code, err.as_str()), (EXIT_OK, ""));
        let report = assert_health_v1(&out);
        assert_eq!(check_by_name(&report, "signer")["level"], "ok");
    }

    #[test]
    fn invalid_local_paths_permissions_and_default_taken_collision() {
        let dir = tempfile::tempdir().unwrap();
        let cred = dir.path().join("cred.nk");
        let cred_text = Credential::generate("deploy").unwrap().render();
        std::fs::write(&cred, cred_text).unwrap();

        let manifests = dir.path().join("manifests");
        std::fs::create_dir(&manifests).unwrap();
        let nested_taken = manifests.join("taken");
        let missing_stage = dir.path().join("no-stage");
        let missing_helper = dir.path().join("no-helper");
        let reboot = dir.path().join("reboot");
        make_executable(&reboot);
        let lock_dir = dir.path().join("lock-dir");
        std::fs::create_dir(&lock_dir).unwrap();

        let cfg = json!({
            "deploy": {
                "repo": "hgl-ai",
                "host": "demo",
                "hub": "nats://127.0.0.1:1",
                "credential": cred,
                "manifests": manifests,
                "taken": nested_taken,
                "installer": "relative/installer",
                "agent": {
                    "platform": "linux-x86_64",
                    "reboot": reboot,
                    "lock": lock_dir,
                    "units": {
                        "deploy": {
                            "helper": missing_helper,
                            "stage": missing_stage,
                            "binary": "relative/binary",
                            "artifact": "hgl-ai-deploy",
                            "service": true,
                        }
                    },
                    "observed": {
                        "deploy": {"binary": reboot},
                        "roles": {"binary": "relative/roles"},
                        "tree": {"binary": missing_helper},
                    }
                }
            }
        });
        let host = write_host(dir.path(), &cfg);
        let (code, out, _) = invoke_host(&["deploy", "health", "--json"], &host);
        assert_eq!(code, EXIT_FAIL);
        let report = assert_health_v1(&out);
        let paths_check = check_by_name(&report, "paths");
        assert_eq!(paths_check["level"], "fail");
        let detail = paths_check["detail"].as_str().unwrap();
        assert!(detail.contains("must be two directories"), "{detail}");
        assert!(detail.contains("installer"), "{detail}");
        assert!(detail.contains("agent.lock"), "{detail}");
        assert!(detail.contains("agent.units.deploy.helper"), "{detail}");
        assert!(detail.contains("agent.units.deploy.stage"), "{detail}");
        assert!(detail.contains("agent.units.deploy.binary"), "{detail}");
        let twice = "agent.observed.deploy is in agent.units too";
        assert!(detail.contains(twice), "{detail}");
        assert!(detail.contains("agent.observed.roles.binary"), "{detail}");
        assert!(detail.contains("agent.observed.tree.binary"), "{detail}");
        // Read-only check must not create any missing directories.
        assert!(!nested_taken.exists());
        assert!(!missing_stage.exists());

        // Non-writable stage, non-executable installer, and unreadable binary must fail.
        let ro_stage = dir.path().join("ro-stage");
        std::fs::create_dir(&ro_stage).unwrap();
        chmod(&ro_stage, 0o555);
        let non_exec_installer = dir.path().join("installer-0644");
        std::fs::write(&non_exec_installer, "").unwrap();
        chmod(&non_exec_installer, 0o644);
        let unreadable_binary = dir.path().join("binary-0111");
        std::fs::write(&unreadable_binary, "").unwrap();
        chmod(&unreadable_binary, 0o111);
        let helper = dir.path().join("helper-ok");
        make_executable(&helper);
        let lock = dir.path().join("agent.lock");

        let perm_cfg = json!({
            "deploy": {
                "repo": "hgl-ai",
                "host": "demo",
                "hub": "nats://127.0.0.1:1",
                "credential": cred,
                "installer": non_exec_installer,
                "agent": {
                    "platform": "linux-x86_64",
                    "reboot": reboot,
                    "lock": lock,
                    "units": {
                        "deploy": {
                            "helper": helper,
                            "stage": ro_stage,
                            "binary": unreadable_binary,
                            "artifact": "hgl-ai-deploy",
                            "service": true,
                        }
                    }
                }
            }
        });
        let perm_host = write_host(dir.path(), &perm_cfg);
        let (code, out, _) = invoke_host(&["deploy", "health", "--json"], &perm_host);
        chmod(&ro_stage, 0o755);
        chmod(&unreadable_binary, 0o755);
        assert_eq!(code, EXIT_FAIL);
        let report = assert_health_v1(&out);
        let detail = check_by_name(&report, "paths")["detail"].as_str().unwrap();
        assert!(detail.contains("installer"), "{detail}");
        assert!(detail.contains("not executable"), "{detail}");
        assert!(detail.contains("agent.units.deploy.stage"), "{detail}");
        assert!(detail.contains("not writable"), "{detail}");
        assert!(detail.contains("agent.units.deploy.binary"), "{detail}");

        // Omitted `taken` defaults to `manifests-taken` beside `manifests`; colliding name fails.
        let colliding_manifests = dir.path().join("manifests-taken");
        std::fs::create_dir(&colliding_manifests).unwrap();
        let collide_cfg = json!({
            "deploy": {
                "repo": "hgl-ai",
                "host": "demo",
                "hub": "nats://127.0.0.1:1",
                "credential": cred,
                "manifests": colliding_manifests,
            }
        });
        let collide_host = write_host(dir.path(), &collide_cfg);
        let (code, out, _) = invoke_host(&["deploy", "health", "--json"], &collide_host);
        assert_eq!(code, EXIT_FAIL);
        let report = assert_health_v1(&out);
        let collide_detail = check_by_name(&report, "paths")["detail"].as_str().unwrap();
        assert!(
            collide_detail.contains("must be two directories"),
            "{collide_detail}"
        );
    }

    #[test]
    fn deploy_health_rejects_extra_args_and_request_without_reading_stdin() {
        let cases: &[&[&str]] = &[
            &["deploy", "health", "extra"],
            &["deploy", "health", "--bogus"],
            &["deploy", "health", "--bogus", "--json"],
            &["deploy", "health", "--request", "-"],
            &["deploy", "health", "--request=-"],
            &["deploy", "health", "--request", "-", "--json"],
            &["deploy", "health", "--request", "/nonexistent/request.json"],
            &["health", "--request", "-"],
            &["health", "extra"],
        ];
        for args in cases {
            let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let mut reader = PanicReader;
            let code = run_args(&TestCli, &owned, parse, &mut reader, &mut out, &mut err);
            let out = String::from_utf8(out).unwrap();
            let err = String::from_utf8(err).unwrap();
            assert_eq!(code, EXIT_USAGE, "{args:?}");
            assert!(out.is_empty(), "{args:?}: {out}");
            assert!(err.contains(USAGE), "{args:?}: {err}");
        }

        // Malformed JSON on stdin with `--request -` must still exit Usage (2), not 1.
        let (code, out, err) = invoke(&["deploy", "health", "--request", "-"], "not json");
        assert_eq!(code, EXIT_USAGE);
        assert!(out.is_empty(), "{out}");
        assert!(err.contains(USAGE), "{err}");
    }
}
