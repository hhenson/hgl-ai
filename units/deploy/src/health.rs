//! Offline diagnostic health checks (`hgl-ai deploy health [--json]`, `health.v1`).

use crate::{Options, local, proto::HostKeys};
use anyhow::Result;
use hgl_ai_kit::{
    Check,
    command::{Command, Ctx, Done, Usage, WithValue},
    hub::cred::Credential,
    settings, way,
};
use serde::Deserialize;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

pub const USAGE: &str = "usage: hgl-ai deploy health [--json] [--host-file FILE]";

#[derive(Default, Deserialize)]
struct ExplicitPaths {
    #[serde(default)]
    taken: Option<PathBuf>,
    #[serde(default)]
    installer: Option<PathBuf>,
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
    let options = match Options::load(&path) {
        Ok(options) => options,
        Err(error) => {
            return vec![Check::fail(
                "settings",
                sanitize(&format!("{error:#}")),
                "correct [deploy] in the host file",
            )];
        }
    };
    let explicit: ExplicitPaths = settings::load_from(&path, "deploy").unwrap_or_default();
    checks_for(&options, &explicit)
}

fn checks_for(options: &Options, explicit: &ExplicitPaths) -> Vec<Check> {
    let mut out = vec![
        check_settings(options),
        check_credential(&options.credential),
    ];
    if let Some(signer) = options.signer.as_deref() {
        out.push(check_signer(signer, &options.keys));
    }
    out.push(check_paths(options, explicit));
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
    match std::fs::File::open(path).and_then(|file| file.metadata()) {
        Ok(meta) if meta.is_file() => Check::ok("credential", "readable"),
        Ok(_) => Check::fail(
            "credential",
            format!("{} is not a regular file", display_path(path)),
            fix,
        ),
        Err(error) => {
            let detail = sanitize(&format!("cannot read {}: {error}", display_path(path)));
            Check::fail("credential", detail, fix)
        }
    }
}

fn check_signer(path: &Path, keys: &HostKeys) -> Check {
    let fix = "set `signer` in [deploy] to a valid NKey credential file";
    if path.as_os_str().is_empty() {
        return Check::fail("signer", "empty signer path", fix);
    }
    match Credential::read(path) {
        Ok(cred) => {
            let public = cred.public_key();
            let identity = sanitize(&cred.identity);
            let in_install = keys.install.is_empty() || keys.install.contains(&public);
            if !keys.restart.contains(&public) && in_install {
                Check::ok("signer", format!("readable (identity {identity})"))
            } else {
                Check::warn(
                    "signer",
                    format!("identity {identity} is not authorized in keys.install"),
                    "list the signer public key in [deploy.keys].install and not in restart",
                )
            }
        }
        Err(error) => Check::fail("signer", sanitize(&format!("{error:#}")), fix),
    }
}

fn resolve_for_compare(path: &Path) -> Option<PathBuf> {
    let abs = std::path::absolute(path).ok()?;
    for ancestor in abs.ancestors() {
        let real = match ancestor.canonicalize() {
            Ok(real) => real,
            Err(e) if e.kind() == ErrorKind::NotFound && !ancestor.is_symlink() => continue,
            Err(_) => return None,
        };
        if ancestor == abs {
            return Some(real);
        }
        let rest = abs.strip_prefix(ancestor).ok()?;
        if rest.components().all(|c| matches!(c, Component::Normal(_))) {
            return Some(real.join(rest));
        }
        return None;
    }
    None
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    let (Some(a), Some(b)) = (resolve_for_compare(a), resolve_for_compare(b)) else {
        return false;
    };
    a.starts_with(&b) || b.starts_with(&a)
}

fn check_dir(label: &str, path: &Path, must_be_absolute: bool, failures: &mut Vec<String>) {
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
        }
        Ok(_) => failures.push(format!("{label} ({shown}) is not a directory")),
        Err(error) => failures.push(format!("{label} ({shown}): {error}")),
    }
}

fn check_file(label: &str, path: &Path, must_be_absolute: bool, failures: &mut Vec<String>) {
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
        Ok(meta) if meta.is_file() => {}
        Ok(_) => failures.push(format!("{label} ({shown}) is not a file")),
        Err(error) => failures.push(format!("{label} ({shown}): {error}")),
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
        Ok(meta) if meta.is_file() => {}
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
            Ok(meta) if meta.is_dir() => {}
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
    check_file("agent.reboot", &agent.reboot, true, failures);
    check_lock(&agent.lock, failures);
    for (unit, local) in &agent.units {
        *checked += 3;
        let helper = format!("agent.units.{unit}.helper");
        let stage = format!("agent.units.{unit}.stage");
        let binary = format!("agent.units.{unit}.binary");
        check_file(&helper, &local.helper, true, failures);
        check_dir(&stage, &local.stage, true, failures);
        check_file(&binary, &local.binary, true, failures);
    }
}

fn check_paths(options: &Options, explicit: &ExplicitPaths) -> Check {
    let mut checked = 0;
    let mut failures = Vec::new();
    let mut warnings = Vec::new();

    if !options.manifests.as_os_str().is_empty() {
        checked += 1;
        check_dir("manifests", &options.manifests, false, &mut failures);
    }
    if let Some(taken) = explicit.taken.as_deref() {
        checked += 1;
        check_taken(taken, &mut failures, &mut warnings);
        if !options.manifests.as_os_str().is_empty()
            && !taken.as_os_str().is_empty()
            && paths_overlap(&options.manifests, taken)
        {
            failures.push("taken and manifests must not overlap".into());
        }
    }
    if let Some(installer) = explicit.installer.as_deref() {
        checked += 1;
        check_file("installer", installer, true, &mut failures);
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
    use hgl_ai_kit::command::{EXIT_FAIL, EXIT_OK, EXIT_USAGE, run};
    use serde_json::{Value, json};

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

    fn invoke(args: &[&str], stdin: &str) -> (i32, String, String) {
        let args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run(&TestCli, &args, &mut stdin.as_bytes(), &mut out, &mut err);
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
            std::fs::write(file, "").unwrap();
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
    fn missing_or_directory_credential() {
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
    }

    #[test]
    fn bad_and_missing_signer_file() {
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
    }

    #[test]
    fn invalid_local_paths_fail_read_only() {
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
        std::fs::write(&reboot, "").unwrap();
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
        assert!(detail.contains("must not overlap"), "{detail}");
        assert!(detail.contains("installer"), "{detail}");
        assert!(detail.contains("agent.lock"), "{detail}");
        assert!(detail.contains("agent.units.deploy.helper"), "{detail}");
        assert!(detail.contains("agent.units.deploy.stage"), "{detail}");
        assert!(detail.contains("agent.units.deploy.binary"), "{detail}");
        // Read-only check must not create any missing directories.
        assert!(!nested_taken.exists());
        assert!(!missing_stage.exists());
    }

    #[test]
    fn deploy_health_rejects_extra_args_and_request() {
        let cases: &[(&[&str], &str)] = &[
            (&["deploy", "health", "extra"], ""),
            (&["deploy", "health", "--bogus"], ""),
            (&["deploy", "health", "--bogus", "--json"], ""),
            (&["deploy", "health", "--request", "-"], "{}"),
            (&["deploy", "health", "--request", "-", "--json"], "{}"),
        ];
        for (args, stdin) in cases {
            let (code, out, err) = invoke(args, stdin);
            assert_eq!(code, EXIT_USAGE, "{args:?}");
            assert!(out.is_empty(), "{args:?}: {out}");
            assert!(err.contains(USAGE), "{args:?}: {err}");
        }
    }
}
