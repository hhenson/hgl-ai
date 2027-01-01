//! The real cap of this tree and the user's systemd, for the tests that run them.
#![allow(dead_code)]
use hgl_ai_tester::exec::launch::PROFILE;
use serde_json::Value;
use std::{path::Path, process::Command, sync::OnceLock};

/// A build directory of its own, as the builder's test of this cap has: Cargo's settings
/// for this test would rebuild shared dependencies (hgl-ai#3474), and `units/cli` also
/// builds a program named `hgl-ai` (hgl-ai#3445).
pub fn real_cap() -> String {
    static CAP: OnceLock<String> = OnceLock::new();
    CAP.get_or_init(|| {
        let test = std::env::current_exe().unwrap();
        let own = test.parent().unwrap().join("real-cap");
        let out = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
            .args(["build", "--locked", "--bin", "hgl-ai"])
            .args(["--message-format=json", "--manifest-path"])
            .arg("../cap/Cargo.toml")
            .env("CARGO_TARGET_DIR", &own)
            .env("CARGO_BUILD_BUILD_DIR", &own)
            .output()
            .unwrap();
        let why = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{why}");
        // With a target triple set, the program is not in `debug/`. Cargo says where.
        let cap = String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find_map(|v| Some(v["executable"].as_str()?.to_owned()))
            .unwrap();
        assert!(Path::new(&cap).starts_with(&own), "{cap}");
        cap
    })
    .clone()
}

/// `systemctl --user` with `args`, on the manager that cap and the tester use: without
/// `XDG_RUNTIME_DIR` (a tester's cleared environment) that is `/run/user/UID` too.
/// Dropped before its end it is killed, so a guard around it holds.
pub async fn systemctl(args: &[&str]) -> String {
    let mut c = tokio::process::Command::new("systemctl");
    c.arg("--user").args(args).kill_on_drop(true);
    if std::env::var_os("XDG_RUNTIME_DIR").is_none_or(|d| d.is_empty()) {
        // SAFETY: getuid has no preconditions.
        let runtime = format!("/run/user/{}", unsafe { libc::getuid() });
        c.env("XDG_RUNTIME_DIR", runtime);
    }
    let out = c.output().await.unwrap();
    let why = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{args:?}: {why}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// Whether this cap makes scopes for steps here, asked as the tester asks it. Only its own
/// word that it took another way counts as no: a probe that fails, fails the test.
pub fn makes_scopes(cap: &str) -> bool {
    let out = Command::new(cap)
        .args(["cap", "1G", "--time", "10s", "--profile", PROFILE])
        .args(["--", "/usr/bin/true"])
        .env("HGL_AI_STEP_POOLED", "1")
        .output()
        .unwrap();
    let text = String::from_utf8(out.stderr).unwrap();
    assert!(out.status.success(), "{}: {text}", out.status);
    let result = text.lines().last().unwrap_or_default();
    let result: Value = serde_json::from_str(result).unwrap_or_else(|e| panic!("{e}: {text}"));
    match result["method"].as_str() {
        Some("scope") => true,
        Some("rlimit") => false,
        _ => panic!("no known method: {text}"),
    }
}
