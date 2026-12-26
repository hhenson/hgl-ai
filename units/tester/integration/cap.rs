//! The real cap of this tree, not the stand-in that takes any name. It is built from
//! `units/cap`, which a pack does not hold, so `tests.toml` has no step for this program:
//! the integration tier runs it from a checkout (hgl-ai#3597).
#![cfg(all(feature = "integration", target_os = "linux"))]
use hgl_ai_tester::exec::launch::PROFILE;
use serde_json::Value;
use std::{path::Path, process::Command};

/// A build directory of its own, as the builder's test of this cap has: Cargo's settings
/// for this test would rebuild shared dependencies (hgl-ai#3474), and `units/cli` also
/// builds a program named `hgl-ai` (hgl-ai#3445).
fn real_cap() -> String {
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
}

#[test]
fn real_cap_knows_the_profile_of_a_step_and_lets_it_only_read_an_sdk() {
    let program = real_cap();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let (work, sdk) = (root.join("work"), root.join("sdk"));
    for dir in [&work, &sdk] {
        std::fs::create_dir(dir).unwrap();
    }
    std::fs::write(sdk.join("version"), "one").unwrap();
    let ask = |profile: &str, grant: bool, script: &str| {
        let mut cap = Command::new(&program);
        cap.args(["cap", "1G", "--profile", profile, "--writable"])
            .arg(&work);
        if grant {
            cap.arg("--readable").arg(&sdk);
        }
        cap.args(["--", "/bin/sh", "-c", script, "step"]).arg(&sdk);
        cap.output().unwrap()
    };
    let read = r#"cat "$1/version""#;
    let out = ask(PROFILE, true, read);
    let why = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{why}");
    assert_eq!(out.stdout, b"one");
    // Without the grant the same read is refused, and with it a write still is.
    assert!(!ask(PROFILE, false, read).status.success());
    assert!(!ask(PROFILE, true, r#": >"$1/new""#).status.success());
    assert!(!sdk.join("new").exists());
    // cap does judge the name: an unknown one is a usage error.
    assert_eq!(ask("unknown", true, read).status.code(), Some(2));
}
