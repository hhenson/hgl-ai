//! Offline diagnostic health checks (`rules health` and `health`).
use crate::health::{HEALTH_USAGE, Rules, check_defaults_str, run_args};
use hgl_ai_kit::command::{self as cli, EXIT_FAIL, EXIT_OK, EXIT_USAGE};
use hgl_ai_kit::hub::cred::Credential;
use hgl_ai_kit::testing::hub_process::OwnedDir;
use hgl_ai_kit::testing::player::Contracts;
use hgl_ai_kit::way::Level;
use serde_json::Value;
use std::io;
use std::path::Path;

fn run_cli(host: &Path, args: &[&str], stdin: &str) -> (i32, String, String) {
    let host_str = host.to_str().unwrap().to_owned();
    let mut argv = vec!["--host-file".to_owned(), host_str];
    argv.extend(args.iter().map(|s| (*s).to_owned()));
    let mut input = stdin.as_bytes();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = cli::run(&Rules, &argv, &mut input, &mut out, &mut err);
    (
        code,
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    )
}

fn run_cli_args(host: &Path, args: &[&str], stdin: &mut dyn io::Read) -> (i32, String, String) {
    let host_str = host.to_str().unwrap().to_owned();
    let mut argv = vec!["--host-file".to_owned(), host_str];
    argv.extend(args.iter().map(|s| (*s).to_owned()));
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = run_args(&argv, cli::parse, stdin, &mut out, &mut err);
    (
        code,
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    )
}

fn assert_health_v1(value: &Value) {
    let mut contracts = Contracts::built().unwrap();
    let errors = contracts.check("health.v1", value);
    assert!(errors.is_empty(), "{errors:?}\n{value}");
}

fn write_host(host: &Path, url: &str, cred: &Path) {
    let url_toml = serde_json::to_string(url).unwrap();
    let cred_toml = serde_json::to_string(&cred.display().to_string()).unwrap();
    let body = format!("[rules.hub]\nurl = {url_toml}\ncredential = {cred_toml}\n");
    std::fs::write(host, body).unwrap();
}

fn check_names(v: &Value) -> Vec<&str> {
    v["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect()
}

#[test]
fn health_reports_ok_for_healthy_config_plain_and_json() {
    let dir = OwnedDir::new("rules-health-ok").unwrap();
    let cred = dir.path().join("rules.nk");
    let rendered = Credential::generate("rules").unwrap().render();
    std::fs::write(&cred, rendered).unwrap();
    let host = dir.path().join("host.toml");
    // Unreachable URL proves health runs offline without connecting to the hub.
    let url = "nats://unreachable.example.invalid:4222";
    write_host(&host, url, &cred);

    let (code, rules_out, err) = run_cli(&host, &["rules", "health"], "");
    assert_eq!((code, err.as_str()), (EXIT_OK, ""));
    let (bare_code, bare_out, bare_err) = run_cli(&host, &["health"], "");
    assert_eq!((bare_code, bare_err.as_str()), (EXIT_OK, ""));
    assert_eq!(rules_out, bare_out);

    let lines: Vec<&str> = rules_out.lines().collect();
    assert_eq!(lines.len(), 4, "{rules_out}");
    assert_eq!(lines[0], format!("rules {}", env!("CARGO_PKG_VERSION")));
    let settings_prefix = format!("ok   settings: url={url} (");
    assert!(lines[1].starts_with(&settings_prefix), "{rules_out}");
    let cred_prefix = "ok   credential: readable (";
    assert!(lines[2].starts_with(cred_prefix), "{rules_out}");
    let defaults_prefix = "ok   defaults: embedded defaults.json valid (";
    assert!(lines[3].starts_with(defaults_prefix), "{rules_out}");
    assert!(lines[3].contains("doc.rules.v2"), "{rules_out}");

    let json_forms: [&[&str]; 4] = [
        &["rules", "health", "--json"],
        &["health", "--json"],
        &["--json", "rules", "health"],
        &["--json", "health"],
    ];
    let mut first: Option<Value> = None;
    for args in json_forms {
        let (code, out, err) = run_cli(&host, args, "");
        assert_eq!((code, err.as_str()), (EXIT_OK, ""), "{args:?}");
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_health_v1(&v);
        assert_eq!(v["unit"], "rules");
        assert_eq!(v["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(check_names(&v), ["settings", "credential", "defaults"]);
        let checks = v["checks"].as_array().unwrap();
        assert!(checks.iter().all(|c| c["level"] == "ok"), "{v}");
        assert!(checks.iter().all(|c| c.get("fix").is_none()), "{v}");
        if let Some(prev) = &first {
            assert_eq!(prev, &v, "{args:?}");
        } else {
            first = Some(v);
        }
    }
}

#[test]
fn health_fails_on_missing_or_bad_rules_hub_settings() {
    let dir = OwnedDir::new("rules-health-bad-settings").unwrap();
    let cred = dir.path().join("rules.nk");
    let cred_toml = serde_json::to_string(&cred.display().to_string()).unwrap();

    // Missing host file.
    let missing = dir.path().join("missing.toml");
    let forms: [&[&str]; 2] = [&["rules", "health", "--json"], &["health", "--json"]];
    for args in forms {
        let (code, out, err) = run_cli(&missing, args, "");
        assert_eq!(code, EXIT_FAIL, "{args:?}");
        assert!(err.contains("a check failed"), "{err}");
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_health_v1(&v);
        assert_eq!(check_names(&v), ["settings", "defaults"]);
        assert_eq!(v["checks"][0]["level"], "fail");
        assert!(v["checks"][0]["fix"].is_string());
        assert_eq!(v["checks"][1]["level"], "ok");
    }
    let (code, text, err) = run_cli(&missing, &["rules", "health"], "");
    assert_eq!(code, EXIT_FAIL);
    assert!(err.contains("a check failed"), "{err}");
    assert!(text.contains("FAIL settings:"), "{text}");
    assert!(text.contains("; fix: "), "{text}");
    assert!(text.contains("ok   defaults:"), "{text}");

    let host = dir.path().join("host.toml");
    let url_line = "url = 'nats://hub.example.invalid:4222'";
    let cred_line = format!("credential = {cred_toml}");
    let bad_cases = [
        ("[rules\n".to_owned(), ""),
        ("[other]\na = 1\n".to_owned(), ""),
        ("rules = 'not-a-table'\n".to_owned(), ""),
        ("[rules]\n".to_owned(), ""),
        (format!("[rules.hub]\n{url_line}\n"), ""),
        (format!("[rules.hub]\n{cred_line}\n"), ""),
        (
            format!("[rules.hub]\n{url_line}\n{cred_line}\nextra = 'secret-val'\n"),
            "secret-val",
        ),
        (format!("[rules.hub]\nurl = '   '\n{cred_line}\n"), ""),
        (
            format!("[rules.hub]\nurl = 'nats://hub.example.invalid:badport'\n{cred_line}\n"),
            "",
        ),
        (
            format!("[rules.hub]\nurl = 'nats://hub.example.invalid:99999'\n{cred_line}\n"),
            "",
        ),
        (
            format!(
                "[rules.hub]\n\
                 url = 'nats://user:badport-secret@hub.example.invalid:badport'\n\
                 {cred_line}\n"
            ),
            "badport-secret",
        ),
        (
            format!("[rules.hub]\nurl = 'nats://:4222'\n{cred_line}\n"),
            "",
        ),
        (
            format!("[rules.hub]\nurl = \"nats://secret\\nforged\"\n{cred_line}\n"),
            "forged",
        ),
    ];
    for (body, forbidden) in bad_cases {
        std::fs::write(&host, &body).unwrap();
        for args in forms {
            let (code, out, err) = run_cli(&host, args, "");
            assert_eq!(code, EXIT_FAIL, "{args:?} {body}");
            assert!(err.contains("a check failed"), "{body}: {err}");
            let v: Value = serde_json::from_str(&out).unwrap();
            assert_health_v1(&v);
            assert_eq!(check_names(&v), ["settings", "defaults"], "{body}: {v}");
            assert_eq!(v["checks"][0]["level"], "fail", "{body}: {v}");
            assert!(v["checks"][0]["fix"].is_string(), "{body}: {v}");
            assert_eq!(v["checks"][1]["level"], "ok", "{body}: {v}");
            if !forbidden.is_empty() {
                let msg = format!("{body} leaked {forbidden}: {out}");
                assert!(!out.contains(forbidden), "{msg}");
            }
        }
    }
}

#[test]
fn health_fails_on_missing_nonfile_and_unreadable_credential() {
    let dir = OwnedDir::new("rules-health-cred").unwrap();
    let host = dir.path().join("host.toml");
    let url = "nats://hub.example.invalid:4222";

    // Missing credential file.
    let missing = dir.path().join("absent.nk");
    write_host(&host, url, &missing);
    let forms: [&[&str]; 2] = [&["rules", "health", "--json"], &["health", "--json"]];
    for args in forms {
        let (code, out, err) = run_cli(&host, args, "");
        assert_eq!(code, EXIT_FAIL, "{args:?}");
        assert!(err.contains("a check failed"), "{err}");
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_health_v1(&v);
        assert_eq!(check_names(&v), ["settings", "credential", "defaults"]);
        assert_eq!(v["checks"][0]["level"], "ok");
        assert_eq!(v["checks"][1]["level"], "fail");
        let detail = v["checks"][1]["detail"].as_str().unwrap();
        assert!(detail.contains("does not exist"), "{detail}");
        assert!(v["checks"][1]["fix"].is_string());
        assert_eq!(v["checks"][2]["level"], "ok");
    }

    // Empty credential path.
    let body = format!("[rules.hub]\nurl = \"{url}\"\ncredential = \"\"\n");
    std::fs::write(&host, body).unwrap();
    let (code, out, _) = run_cli(&host, &["rules", "health", "--json"], "");
    assert_eq!(code, EXIT_FAIL);
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_health_v1(&v);
    assert_eq!(v["checks"][1]["level"], "fail");
    let detail = v["checks"][1]["detail"].as_str().unwrap();
    assert!(detail.contains("empty"), "{detail}");

    // Directory instead of a regular file.
    let subdir = dir.path().join("cred-dir");
    std::fs::create_dir(&subdir).unwrap();
    write_host(&host, url, &subdir);
    let (code, out, _) = run_cli(&host, &["rules", "health", "--json"], "");
    assert_eq!(code, EXIT_FAIL);
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_health_v1(&v);
    assert_eq!(v["checks"][1]["level"], "fail");
    let detail = v["checks"][1]["detail"].as_str().unwrap();
    assert!(detail.contains("not a regular file"), "{detail}");

    #[cfg(unix)]
    {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        // Dangling symlink.
        let dangling = dir.path().join("dangling.nk");
        symlink(dir.path().join("nowhere.nk"), &dangling).unwrap();
        write_host(&host, url, &dangling);
        let (code, out, _) = run_cli(&host, &["rules", "health", "--json"], "");
        assert_eq!(code, EXIT_FAIL);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_health_v1(&v);
        assert_eq!(v["checks"][1]["level"], "fail");
        let detail = v["checks"][1]["detail"].as_str().unwrap();
        assert!(detail.contains("does not exist"), "{detail}");

        // Unreadable regular file (skip when running as root).
        let unreadable = dir.path().join("unreadable.nk");
        std::fs::write(&unreadable, "seed").unwrap();
        let none = std::fs::Permissions::from_mode(0o000);
        std::fs::set_permissions(&unreadable, none).unwrap();
        if std::fs::File::open(&unreadable).is_err() {
            write_host(&host, url, &unreadable);
            let (code, out, _) = run_cli(&host, &["rules", "health", "--json"], "");
            assert_eq!(code, EXIT_FAIL);
            let v: Value = serde_json::from_str(&out).unwrap();
            assert_health_v1(&v);
            assert_eq!(v["checks"][1]["level"], "fail");
            let detail = v["checks"][1]["detail"].as_str().unwrap();
            assert!(detail.contains("cannot read"), "{detail}");
        }
        let rw = std::fs::Permissions::from_mode(0o600);
        std::fs::set_permissions(&unreadable, rw).unwrap();
    }
}

#[test]
fn defaults_check_validates_embedded_and_rejects_broken_documents() {
    let ok = check_defaults_str(include_str!("../defaults.json"));
    assert_eq!(ok.name, "defaults");
    assert_eq!(ok.level, Level::Ok);
    assert!(ok.fix.is_none());

    let bad_json = check_defaults_str("{not json");
    assert_eq!(bad_json.level, Level::Fail);
    let d = &bad_json.detail;
    assert!(d.contains("failed to parse"), "{d}");
    assert!(bad_json.fix.is_some());

    let bad_schema = check_defaults_str(r#"{"tasks_in_hand":"bad"}"#);
    assert_eq!(bad_schema.level, Level::Fail);
    let d = &bad_schema.detail;
    assert!(d.contains("invalid"), "{d}");
    assert!(bad_schema.fix.is_some());

    let bad_typed_json = r#"{"stall_limits":{"controller_inbox_overdue":"0s"}}"#;
    let bad_typed = check_defaults_str(bad_typed_json);
    assert_eq!(bad_typed.level, Level::Fail);
    let d = &bad_typed.detail;
    assert!(d.contains("positive duration"), "{d}");
    assert!(bad_typed.fix.is_some());
}

#[test]
fn health_rejects_extra_args_and_request_with_usage() {
    struct PanicRead;
    impl io::Read for PanicRead {
        fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            panic!("stdin must not be read for invalid health invocations");
        }
    }

    let dir = OwnedDir::new("rules-health-usage").unwrap();
    let cred = dir.path().join("rules.nk");
    std::fs::write(&cred, "seed").unwrap();
    let host = dir.path().join("host.toml");
    write_host(&host, "nats://hub.example.invalid:4222", &cred);

    // Direct Rules::run rejection via hgl_ai_kit::command::run.
    let direct: [(&[&str], &str); 5] = [
        (&["rules", "health", "extra"], ""),
        (&["rules", "health", "--json", "extra"], ""),
        (&["rules", "health", "--unknown"], ""),
        (&["rules", "health", "--request", "-"], "{}"),
        (&["rules", "health", "--json", "--request", "-"], "{}"),
    ];
    for (args, stdin) in direct {
        let (code, out, err) = run_cli(&host, args, stdin);
        assert_eq!(code, EXIT_USAGE, "{args:?}: out={out} err={err}");
        assert!(out.is_empty(), "{args:?}: {out}");
        assert!(err.contains(HEALTH_USAGE), "{args:?}: {err}");
    }

    // Pre-parse rejection via run_args without reading stdin.
    let preparse: [&[&str]; 5] = [
        &["rules", "health", "--request", "-"],
        &["rules", "health", "--json", "--request=-"],
        &["health", "--request", "-"],
        &["health", "extra"],
        &["rules", "health", "extra"],
    ];
    for args in preparse {
        let mut reader = PanicRead;
        let (code, out, err) = run_cli_args(&host, args, &mut reader);
        assert_eq!(code, EXIT_USAGE, "{args:?}: out={out} err={err}");
        assert!(out.is_empty(), "{args:?}: {out}");
        assert!(err.contains(HEALTH_USAGE), "{args:?}: {err}");
    }
}

#[test]
fn health_omits_url_userinfo_and_escapes_control_characters() {
    let dir = OwnedDir::new("rules-health-redact").unwrap();
    let cred = dir.path().join("cred\nFAIL defaults: forged\x1b[31m.nk");
    std::fs::write(&cred, "seed").unwrap();
    let host = dir.path().join("host.toml");

    let cases: [(&str, &str, &[&str]); 6] = [
        (
            "nats://alice-user:supersecretpass123@hub.example.invalid:4222",
            "url=nats://hub.example.invalid:4222 (",
            &["alice-user", "supersecretpass123"],
        ),
        (
            "bob-user:example-pass-456@hub.example.invalid:4222",
            "url=nats://hub.example.invalid:4222 (",
            &["bob-user", "example-pass-456"],
        ),
        (
            "bare-secret-789@hub.example.invalid:4222",
            "url=nats://hub.example.invalid:4222 (",
            &["bare-secret-789"],
        ),
        (
            "tls://carol-user:tls-secret-999@hub.example.invalid:4222",
            "url=tls://hub.example.invalid:4222 (",
            &["carol-user", "tls-secret-999"],
        ),
        ("nats://[::1]:4222", "url=nats://[::1]:4222 (", &[]),
        (
            "nats://dave-user:ipv6-secret-321@[::1]:4222",
            "url=nats://[::1]:4222 (",
            &["dave-user", "ipv6-secret-321"],
        ),
    ];
    for (url, expected, leaks) in cases {
        write_host(&host, url, &cred);
        let (code, out, err) = run_cli(&host, &["rules", "health"], "");
        assert_eq!((code, err.as_str()), (EXIT_OK, ""), "{url}");
        assert_eq!(out.lines().count(), 4, "{out}");
        assert!(out.contains(expected), "{url}: {out}");
        assert!(!out.contains('\x1b'), "{out}");
        assert!(out.contains(r"\nFAIL defaults: forged"), "{out}");
        assert!(out.contains(r"\u{1b}"), "{out}");
        for leak in leaks {
            assert!(!out.contains(leak), "{url} leaked {leak}: {out}");
        }

        let (code, json_out, err) = run_cli(&host, &["rules", "health", "--json"], "");
        assert_eq!((code, err.as_str()), (EXIT_OK, ""), "{url}");
        assert!(json_out.contains(expected), "{url}: {json_out}");
        for leak in leaks {
            let msg = format!("{url} leaked {leak}: {json_out}");
            assert!(!json_out.contains(leak), "{msg}");
        }
        let v: Value = serde_json::from_str(&json_out).unwrap();
        assert_health_v1(&v);
    }
}
