//! Offline diagnostic checks for `hgl-ai coordinator health [--json]` and
//! `hgl-ai-coordinator health [--json]` (`health.v1`, #5532).
use hgl_ai_coordinator::health;
use hgl_ai_kit::{
    Check, command,
    testing::{hub_process::OwnedDir, player::Contracts},
};
use serde_json::{Value, json};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

struct HealthCmd;

impl command::Command for HealthCmd {
    fn unit(&self) -> &str {
        "coordinator"
    }

    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    fn checks(&self, ctx: &command::Ctx) -> Vec<Check> {
        health::checks(ctx)
    }

    fn run(&self, ctx: &command::Ctx) -> anyhow::Result<command::Done> {
        if health::asked(ctx)? {
            return health::run(self, ctx);
        }
        anyhow::bail!("unexpected non-health invocation")
    }
}

struct PanicRead;

impl io::Read for PanicRead {
    fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        panic!("stdin must not be read when --request is rejected");
    }
}

fn run_with_stdin(args: &[&str], stdin: &mut dyn io::Read) -> (i32, String, String) {
    let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
    let parsed = health::parse_args(&args, stdin);
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = command::run_parsed(&HealthCmd, &args, parsed, stdin, &mut out, &mut err);
    let text = |b| String::from_utf8(b).unwrap();
    (code, text(out), text(err))
}

fn run(args: &[&str]) -> (i32, String, String) {
    run_with_stdin(args, &mut io::empty())
}

fn common_contracts() -> Contracts {
    Contracts::open(&[PathBuf::from("../../contracts/common")]).unwrap()
}

fn assert_health_v1(contracts: &mut Contracts, value: &Value) {
    let errors = contracts.check("health.v1", value);
    assert!(errors.is_empty(), "{errors:?}: {value}");
}

fn write_host(path: &Path, cred: &Path, landing: &Path, bind_seconds: u32, extra: &str) {
    let text = format!(
        "[coordinator]\n\
         bind_seconds = {bind_seconds}\n\
         landing = {landing:?}\n\
         [coordinator.hub]\n\
         url = \"nats://127.0.0.1:1\"\n\
         credential = {cred:?}\n\
         {extra}"
    );
    fs::write(path, text).unwrap();
}

fn fixture(dir: &OwnedDir, bind_seconds: u32, extra: &str) -> (PathBuf, PathBuf, PathBuf) {
    let cred = dir.path().join("coordinator.nk");
    let landing = dir.path().join("landing.toml");
    let host = dir.path().join("host.toml");
    let policy = "[github.gate.demo]\n[landing]\noverriders = []\n";
    fs::write(&cred, "placeholder-seed\n").unwrap();
    fs::write(&landing, policy).unwrap();
    write_host(&host, &cred, &landing, bind_seconds, extra);
    (host, cred, landing)
}

#[test]
fn healthy_config_passes_for_both_health_and_coordinator_health() {
    let mut contracts = common_contracts();
    let dir = OwnedDir::new("coordinator-health-ok").unwrap();
    let (host, cred, landing) = fixture(&dir, 30, "");
    let host_s = host.to_str().unwrap();

    // Plain-text output is identical for ["health"] and ["coordinator", "health"].
    let (code_a, out_a, err_a) = run(&["health", "--host-file", host_s]);
    let (code_b, out_b, err_b) = run(&["coordinator", "health", "--host-file", host_s]);
    assert_eq!((code_a, err_a.as_str()), (command::EXIT_OK, ""));
    assert_eq!((code_b, err_b.as_str()), (command::EXIT_OK, ""));
    assert_eq!(out_a, out_b);
    let lines: Vec<&str> = out_a.lines().collect();
    assert_eq!(lines.len(), 5, "{out_a}");
    assert_eq!(
        lines[0],
        format!("coordinator {}", env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(lines[1], "ok   settings: bind_seconds 30");
    assert_eq!(lines[2], "ok   credential: readable");
    assert_eq!(lines[3], "ok   landing: demo: served");
    assert!(
        lines[4].starts_with("ok   tuning: history_reads 64"),
        "{out_a}"
    );

    // JSON output matches health.v1 for both forms.
    let (code_a, out_a, err_a) = run(&["health", "--json", "--host-file", host_s]);
    let coord_json = ["coordinator", "health", "--json", "--host-file", host_s];
    let (code_b, out_b, err_b) = run(&coord_json);
    assert_eq!((code_a, err_a.as_str()), (command::EXIT_OK, ""));
    assert_eq!((code_b, err_b.as_str()), (command::EXIT_OK, ""));
    assert_eq!(out_a, out_b);
    let parsed: Value = serde_json::from_str(&out_a).unwrap();
    assert_health_v1(&mut contracts, &parsed);
    assert_eq!(parsed["unit"], "coordinator");
    assert_eq!(parsed["version"], env!("CARGO_PKG_VERSION"));
    let checks = parsed["checks"].as_array().unwrap();
    assert_eq!(checks.len(), 4);
    let mut names = Vec::new();
    for check in checks {
        names.push(check["name"].as_str().unwrap());
    }
    assert_eq!(names, ["settings", "credential", "landing", "tuning"]);
    assert!(checks.iter().all(|c| c["level"] == "ok"), "{parsed}");

    // Custom valid tuning and followed / empty landing policies stay ok.
    let followed = "[github.gate.demo]\nfollowed = true\n[landing]\noverriders = []\n";
    let tuning = "[coordinator.tuning]\nhistory_reads = 16\n";
    fs::write(&landing, followed).unwrap();
    write_host(&host, &cred, &landing, 45, tuning);
    let (code, out, err) = run(&coord_json);
    assert_eq!((code, err.as_str()), (command::EXIT_OK, ""));
    let parsed: Value = serde_json::from_str(&out).unwrap();
    assert_health_v1(&mut contracts, &parsed);
    assert_eq!(parsed["checks"][0]["detail"], "bind_seconds 45");
    assert_eq!(parsed["checks"][2]["detail"], "demo: followed");
    let detail = parsed["checks"][3]["detail"].as_str().unwrap();
    assert!(detail.contains("history_reads 16 (default 64)"), "{parsed}");

    let empty = "[github.gate]\n[landing]\noverriders = []\n";
    fs::write(&landing, empty).unwrap();
    let (code, out, _) = run(&["health", "--json", "--host-file", host_s]);
    assert_eq!(code, command::EXIT_OK);
    let parsed: Value = serde_json::from_str(&out).unwrap();
    assert_health_v1(&mut contracts, &parsed);
    assert_eq!(parsed["checks"][2]["detail"], "loaded (no repositories)");
}

#[test]
fn invalid_bind_seconds_fails_settings_and_reports_other_checks() {
    let mut contracts = common_contracts();
    let dir = OwnedDir::new("coordinator-health-bind").unwrap();
    let (host, _, _) = fixture(&dir, 0, "");
    let host_s = host.to_str().unwrap();

    for argv in [
        &["health", "--json", "--host-file", host_s][..],
        &["coordinator", "health", "--json", "--host-file", host_s],
    ] {
        let (code, out, err) = run(argv);
        assert_eq!(code, command::EXIT_FAIL, "{argv:?}: {out}");
        assert!(err.contains("a check failed"), "{err}");
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_health_v1(&mut contracts, &parsed);
        let checks = parsed["checks"].as_array().unwrap();
        assert_eq!(checks.len(), 4);
        assert_eq!(checks[0]["name"], "settings");
        assert_eq!(checks[0]["level"], "fail");
        assert!(checks[0]["fix"].is_string());
        assert_eq!(checks[1]["level"], "ok");
        assert_eq!(checks[2]["level"], "ok");
        assert_eq!(checks[3]["level"], "ok");
    }

    let (code, out, err) = run(&["coordinator", "health", "--host-file", host_s]);
    assert_eq!(code, command::EXIT_FAIL);
    assert!(err.contains("a check failed"), "{err}");
    assert!(
        out.contains("FAIL settings: bind_seconds must be greater than 0"),
        "{out}"
    );
    assert!(out.contains("ok   credential: readable"), "{out}");
}

#[test]
fn missing_or_invalid_host_settings_fail_cleanly() {
    let mut contracts = common_contracts();
    let dir = OwnedDir::new("coordinator-health-settings").unwrap();
    let missing = dir.path().join("absent.toml");
    let missing_s = missing.to_str().unwrap();

    let argv = ["coordinator", "health", "--json", "--host-file", missing_s];
    let (code, out, err) = run(&argv);
    assert_eq!(code, command::EXIT_FAIL);
    assert!(err.contains("a check failed"), "{err}");
    let parsed: Value = serde_json::from_str(&out).unwrap();
    assert_health_v1(&mut contracts, &parsed);
    let checks = parsed["checks"].as_array().unwrap();
    assert_eq!(checks.len(), 1);
    assert_eq!(checks[0]["name"], "settings");
    assert_eq!(checks[0]["level"], "fail");

    // Malformed TOML must fail settings without leaking secret-like file text.
    let secret = ["sk-", "ant-secret0123456789abcdef"].concat();
    let bad = dir.path().join("broken.toml");
    let broken = format!("[coordinator]\nbroken = \"{secret}\n");
    fs::write(&bad, broken).unwrap();
    let bad_s = bad.to_str().unwrap();
    let (code, out, _) = run(&["health", "--json", "--host-file", bad_s]);
    assert_eq!(code, command::EXIT_FAIL);
    assert!(!out.contains(&secret), "{out}");
    let parsed: Value = serde_json::from_str(&out).unwrap();
    assert_health_v1(&mut contracts, &parsed);
    assert_eq!(parsed["checks"][0]["name"], "settings");
    assert_eq!(parsed["checks"][0]["level"], "fail");

    // Missing required [coordinator] key fails settings.
    fs::write(&bad, "[coordinator]\nbind_seconds = 30\n").unwrap();
    let (code, out, _) = run(&["coordinator", "health", "--json", "--host-file", bad_s]);
    assert_eq!(code, command::EXIT_FAIL);
    let parsed: Value = serde_json::from_str(&out).unwrap();
    assert_health_v1(&mut contracts, &parsed);
    assert_eq!(parsed["checks"][0]["name"], "settings");
    assert_eq!(parsed["checks"][0]["level"], "fail");
}

#[test]
fn missing_or_directory_credential_fails_credential_check() {
    let mut contracts = common_contracts();
    let dir = OwnedDir::new("coordinator-health-cred").unwrap();
    let (host, cred, landing) = fixture(&dir, 30, "");
    let host_s = host.to_str().unwrap();

    fs::remove_file(&cred).unwrap();
    let (code, out, _) = run(&["coordinator", "health", "--json", "--host-file", host_s]);
    assert_eq!(code, command::EXIT_FAIL);
    let parsed: Value = serde_json::from_str(&out).unwrap();
    assert_health_v1(&mut contracts, &parsed);
    assert_eq!(parsed["checks"][0]["level"], "ok");
    assert_eq!(parsed["checks"][1]["name"], "credential");
    assert_eq!(parsed["checks"][1]["level"], "fail");
    assert!(parsed["checks"][1]["fix"].is_string());
    assert_eq!(parsed["checks"][2]["level"], "ok");
    assert_eq!(parsed["checks"][3]["level"], "ok");

    // A directory is not a readable credential file.
    write_host(&host, dir.path(), &landing, 30, "");
    let (code, out, _) = run(&["health", "--json", "--host-file", host_s]);
    assert_eq!(code, command::EXIT_FAIL);
    let parsed: Value = serde_json::from_str(&out).unwrap();
    assert_health_v1(&mut contracts, &parsed);
    assert_eq!(parsed["checks"][1]["name"], "credential");
    assert_eq!(parsed["checks"][1]["level"], "fail");
    let detail = parsed["checks"][1]["detail"].as_str().unwrap();
    assert!(detail.contains("not a regular file"), "{parsed}");
}

#[test]
fn missing_or_unparseable_landing_policy_fails_landing_check() {
    let mut contracts = common_contracts();
    let dir = OwnedDir::new("coordinator-health-landing").unwrap();
    let (host, _, landing) = fixture(&dir, 30, "");
    let host_s = host.to_str().unwrap();

    // Missing landing file.
    fs::remove_file(&landing).unwrap();
    let (code, out, _) = run(&["coordinator", "health", "--json", "--host-file", host_s]);
    assert_eq!(code, command::EXIT_FAIL);
    let parsed: Value = serde_json::from_str(&out).unwrap();
    assert_health_v1(&mut contracts, &parsed);
    assert_eq!(parsed["checks"][0]["level"], "ok");
    assert_eq!(parsed["checks"][1]["level"], "ok");
    assert_eq!(parsed["checks"][2]["name"], "landing");
    assert_eq!(parsed["checks"][2]["level"], "fail");
    assert!(parsed["checks"][2]["fix"].is_string());
    assert_eq!(parsed["checks"][3]["level"], "ok");

    // Unparseable TOML containing a secret must fail without echoing file lines.
    let secret = ["ghp_", "1234567890abcdef1234567890"].concat();
    let broken = format!("[github\ntoken = \"{secret}\"\n");
    fs::write(&landing, broken).unwrap();
    let (code, out, _) = run(&["health", "--json", "--host-file", host_s]);
    assert_eq!(code, command::EXIT_FAIL);
    assert!(!out.contains(&secret), "{out}");
    let parsed: Value = serde_json::from_str(&out).unwrap();
    assert_health_v1(&mut contracts, &parsed);
    assert_eq!(parsed["checks"][2]["name"], "landing");
    assert_eq!(parsed["checks"][2]["level"], "fail");
    let detail = parsed["checks"][2]["detail"].as_str().unwrap();
    assert!(detail.contains("at line 1"), "{detail}");

    // Type mismatch with an unrecognized literal value must never echo that value.
    let typed = "[github.gate.demo]\nfollowed = \"SECRETMARK\"\n[landing]\noverriders = []\n";
    fs::write(&landing, typed).unwrap();
    for argv in [
        &["health", "--json", "--host-file", host_s][..],
        &["coordinator", "health", "--json", "--host-file", host_s],
    ] {
        let (code, out, err) = run(argv);
        assert_eq!(code, command::EXIT_FAIL, "{argv:?}");
        assert!(!out.contains("SECRETMARK"), "{out}");
        assert!(!err.contains("SECRETMARK"), "{err}");
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_health_v1(&mut contracts, &parsed);
        assert_eq!(parsed["checks"][2]["name"], "landing");
        assert_eq!(parsed["checks"][2]["level"], "fail");
        let detail = parsed["checks"][2]["detail"].as_str().unwrap();
        assert!(detail.contains("a value of the wrong type"), "{detail}");
        assert!(detail.contains("github.gate.demo.followed"), "{detail}");
    }
    let (code, out, err) = run(&["coordinator", "health", "--host-file", host_s]);
    assert_eq!(code, command::EXIT_FAIL);
    assert!(!out.contains("SECRETMARK"), "{out}");
    assert!(!err.contains("SECRETMARK"), "{err}");

    // Valid TOML that does not satisfy LandingSettings fails landing check.
    fs::write(&landing, "[other]\nvalue = 1\n").unwrap();
    let (code, out, _) = run(&["coordinator", "health", "--json", "--host-file", host_s]);
    assert_eq!(code, command::EXIT_FAIL);
    let parsed: Value = serde_json::from_str(&out).unwrap();
    assert_health_v1(&mut contracts, &parsed);
    assert_eq!(parsed["checks"][2]["name"], "landing");
    assert_eq!(parsed["checks"][2]["level"], "fail");
    let detail = parsed["checks"][2]["detail"].as_str().unwrap();
    assert!(detail.contains("missing key `github`"), "{detail}");
}

#[cfg(target_os = "linux")]
fn make_fifo(path: &Path) {
    use std::ffi::{CString, c_char, c_int};
    use std::os::unix::ffi::OsStrExt as _;
    unsafe extern "C" {
        fn mkfifo(pathname: *const c_char, mode: u32) -> c_int;
    }
    let c_path = CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: `c_path` is a NUL-terminated path passed to libc `mkfifo`.
    let rc = unsafe { mkfifo(c_path.as_ptr(), 0o600) };
    assert_eq!(rc, 0, "mkfifo failed: {}", io::Error::last_os_error());
}

#[cfg(target_os = "linux")]
#[test]
fn fifo_paths_fail_without_blocking() {
    let mut contracts = common_contracts();
    let dir = OwnedDir::new("coordinator-health-fifo").unwrap();
    let (host, cred, landing) = fixture(&dir, 30, "");
    let host_s = host.to_str().unwrap();
    let fifo = dir.path().join("pipe");
    make_fifo(&fifo);

    // Writerless FIFO as credential must not block open(2).
    write_host(&host, &fifo, &landing, 30, "");
    for argv in [
        &["health", "--json", "--host-file", host_s][..],
        &["coordinator", "health", "--json", "--host-file", host_s],
    ] {
        let (code, out, _) = run(argv);
        assert_eq!(code, command::EXIT_FAIL, "{argv:?}");
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_health_v1(&mut contracts, &parsed);
        assert_eq!(parsed["checks"][1]["name"], "credential");
        assert_eq!(parsed["checks"][1]["level"], "fail");
        let detail = parsed["checks"][1]["detail"].as_str().unwrap();
        assert!(detail.contains("not a regular file"), "{detail}");
    }

    // Writerless FIFO as landing policy must not block open(2) or read.
    write_host(&host, &cred, &fifo, 30, "");
    for argv in [
        &["health", "--json", "--host-file", host_s][..],
        &["coordinator", "health", "--json", "--host-file", host_s],
    ] {
        let (code, out, _) = run(argv);
        assert_eq!(code, command::EXIT_FAIL, "{argv:?}");
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_health_v1(&mut contracts, &parsed);
        assert_eq!(parsed["checks"][2]["name"], "landing");
        assert_eq!(parsed["checks"][2]["level"], "fail");
        let detail = parsed["checks"][2]["detail"].as_str().unwrap();
        assert!(detail.contains("not a regular file"), "{detail}");
    }

    // Writerless FIFO as host file must not block open(2) or read.
    let fifo_s = fifo.to_str().unwrap();
    let argv = ["coordinator", "health", "--json", "--host-file", fifo_s];
    let (code, out, _) = run(&argv);
    assert_eq!(code, command::EXIT_FAIL);
    let parsed: Value = serde_json::from_str(&out).unwrap();
    assert_health_v1(&mut contracts, &parsed);
    assert_eq!(parsed["checks"][0]["name"], "settings");
    assert_eq!(parsed["checks"][0]["level"], "fail");
    let detail = parsed["checks"][0]["detail"].as_str().unwrap();
    assert!(detail.contains("not a regular file"), "{detail}");
}

#[test]
fn token_shaped_paths_are_redacted_in_error_details() {
    let mut contracts = common_contracts();
    let dir = OwnedDir::new("coordinator-health-redact").unwrap();
    let (host, cred, landing) = fixture(&dir, 30, "");
    let host_s = host.to_str().unwrap();
    let token = ["ghp_", "1234567890abcdef1234567890"].concat();

    // Missing credential path with token-shaped filename.
    let missing_cred = dir.path().join(format!("{token}.nk"));
    write_host(&host, &missing_cred, &landing, 30, "");
    let (code, out, _) = run(&["coordinator", "health", "--json", "--host-file", host_s]);
    assert_eq!(code, command::EXIT_FAIL);
    assert!(!out.contains(&token), "{out}");
    assert!(out.contains("[redacted]"), "{out}");
    let parsed: Value = serde_json::from_str(&out).unwrap();
    assert_health_v1(&mut contracts, &parsed);
    assert_eq!(parsed["checks"][1]["level"], "fail");

    // Missing and invalid landing paths with token-shaped filename.
    let token_landing = dir.path().join(format!("{token}.toml"));
    write_host(&host, &cred, &token_landing, 30, "");
    let (code, out, _) = run(&["health", "--json", "--host-file", host_s]);
    assert_eq!(code, command::EXIT_FAIL);
    assert!(!out.contains(&token), "{out}");
    assert!(out.contains("[redacted]"), "{out}");
    let parsed: Value = serde_json::from_str(&out).unwrap();
    assert_health_v1(&mut contracts, &parsed);
    assert_eq!(parsed["checks"][2]["level"], "fail");

    fs::write(&token_landing, "[other]\nvalue = 1\n").unwrap();
    let (code, out, _) = run(&["coordinator", "health", "--json", "--host-file", host_s]);
    assert_eq!(code, command::EXIT_FAIL);
    assert!(!out.contains(&token), "{out}");
    assert!(out.contains("[redacted]"), "{out}");
    let parsed: Value = serde_json::from_str(&out).unwrap();
    assert_health_v1(&mut contracts, &parsed);
    assert_eq!(parsed["checks"][2]["level"], "fail");

    // Missing and invalid host file paths with token-shaped filename.
    let token_host = dir.path().join(format!("{token}-host.toml"));
    let host_t = token_host.to_str().unwrap();
    let argv = ["coordinator", "health", "--json", "--host-file", host_t];
    let (code, out, _) = run(&argv);
    assert_eq!(code, command::EXIT_FAIL);
    assert!(!out.contains(&token), "{out}");
    assert!(out.contains("[redacted]"), "{out}");
    let parsed: Value = serde_json::from_str(&out).unwrap();
    assert_health_v1(&mut contracts, &parsed);
    assert_eq!(parsed["checks"][0]["level"], "fail");

    fs::write(&token_host, "[coordinator]\nbind_seconds = 30\n").unwrap();
    let (code, out, _) = run(&argv);
    assert_eq!(code, command::EXIT_FAIL);
    assert!(!out.contains(&token), "{out}");
    assert!(out.contains("[redacted]"), "{out}");
    let parsed: Value = serde_json::from_str(&out).unwrap();
    assert_health_v1(&mut contracts, &parsed);
    assert_eq!(parsed["checks"][0]["level"], "fail");
}

#[test]
fn bad_tuning_warns_and_falls_back_to_defaults() {
    let mut contracts = common_contracts();
    let dir = OwnedDir::new("coordinator-health-tuning").unwrap();
    let extra = "[coordinator.tuning]\n\
                 history_reads = 0\n\
                 escalation_bytes = 2048\n\
                 bogus = 1\n";
    let (host, cred, landing) = fixture(&dir, 30, extra);
    let host_s = host.to_str().unwrap();

    for argv in [
        &["health", "--json", "--host-file", host_s][..],
        &["coordinator", "health", "--json", "--host-file", host_s],
    ] {
        let (code, out, err) = run(argv);
        assert_eq!((code, err.as_str()), (command::EXIT_OK, ""), "{argv:?}");
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_health_v1(&mut contracts, &parsed);
        let tuning = &parsed["checks"][3];
        assert_eq!(tuning["name"], "tuning");
        assert_eq!(tuning["level"], "warn");
        assert!(tuning["fix"].is_string());
        let detail = tuning["detail"].as_str().unwrap();
        assert!(detail.contains("history_reads is 0"), "{detail}");
        assert!(detail.contains("unknown key bogus"), "{detail}");
        assert!(detail.contains("history_reads 64 (default 64)"), "{detail}");
        assert!(
            detail.contains("escalation_bytes 2048 (default 1024)"),
            "{detail}"
        );
    }

    // Non-table tuning warns and falls back to defaults.
    write_host(&host, &cred, &landing, 30, "");
    let text = fs::read_to_string(&host).unwrap();
    let text = text.replace("[coordinator]\n", "[coordinator]\ntuning = 3\n");
    fs::write(&host, text).unwrap();
    let (code, out, err) = run(&["coordinator", "health", "--json", "--host-file", host_s]);
    assert_eq!((code, err.as_str()), (command::EXIT_OK, ""));
    let parsed: Value = serde_json::from_str(&out).unwrap();
    assert_health_v1(&mut contracts, &parsed);
    assert_eq!(parsed["checks"][3]["level"], "warn");
    let detail = parsed["checks"][3]["detail"].as_str().unwrap();
    assert!(detail.contains("tuning is not a table"), "{parsed}");
}

#[test]
fn usage_errors_reject_extra_args_request_and_duplicate_flags() {
    for bad in [
        &["health", "extra"][..],
        &["coordinator", "health", "extra"],
        &["health", "--unknown"],
        &["coordinator", "health", "--unknown"],
        &["health", "--request", "missing.json"],
        &["coordinator", "health", "--request=missing.json"],
        &["health", "--request"],
        &["--request", "missing.json", "coordinator", "health"],
        &["health", "--json", "--json"],
        &["--json", "coordinator", "health", "--json"],
        &["health", "--host-file", "a", "--host-file", "b"],
        &["coordinator", "health", "--host-file"],
    ] {
        let (code, out, err) = run(bad);
        assert_eq!(code, command::EXIT_USAGE, "{bad:?}: {err}");
        assert_eq!(out, "", "{bad:?}");
        assert!(err.contains("coordinator health"), "{bad:?}: {err}");
    }

    for stdin_req in [
        &["health", "--request", "-"][..],
        &["coordinator", "health", "--request", "-"],
    ] {
        let (code, out, err) = run_with_stdin(stdin_req, &mut PanicRead);
        assert_eq!(code, command::EXIT_USAGE, "{stdin_req:?}: {err}");
        assert_eq!(out, "", "{stdin_req:?}");
        assert!(err.contains("no request file"), "{stdin_req:?}: {err}");
    }

    // Direct asked() checks work even when Ctx is constructed without check_raw.
    let ok_ctx = |args: &[&str]| command::Ctx {
        args: args.iter().map(|a| (*a).to_owned()).collect(),
        ..Default::default()
    };
    assert!(health::asked(&ok_ctx(&["health"])).unwrap());
    assert!(health::asked(&ok_ctx(&["coordinator", "health"])).unwrap());
    for other in [
        &[][..],
        &["serve"],
        &["why", "demo#1"],
        &["coordinator", "why", "demo#1"],
        &["accounts"],
        &["coordinator", "accounts"],
    ] {
        assert!(!health::asked(&ok_ctx(other)).unwrap(), "{other:?}");
    }
    let with_req = command::Ctx {
        args: ["coordinator", "health"].map(str::to_owned).to_vec(),
        request: Some(json!({})),
        ..Default::default()
    };
    let err = health::asked(&with_req).unwrap_err();
    assert_eq!(command::exit_code_for(&err), command::EXIT_USAGE);
    let err = health::asked(&ok_ctx(&["coordinator", "health", "extra"])).unwrap_err();
    assert_eq!(command::exit_code_for(&err), command::EXIT_USAGE);

    // Non-health commands are ignored by check_raw, including a file named "health".
    for other in [
        &["why", "demo#1", "--json", "--json"][..],
        &["--host-file", "health"],
        &["accounts", "--json"],
    ] {
        let raw: Vec<String> = other.iter().map(|a| (*a).to_owned()).collect();
        assert!(!health::check_raw(&raw).unwrap(), "{other:?}");
    }
}
