//! From a checkout: the step `landing` of the integration `packed.toml` as the tester runs it, on
//! a pack as the builder lays it out. The tester clears the environment and runs no shell.
use crate::ok;
use serde_json::json;
use std::{
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

const TESTS: &str = include_str!("../../packed.toml");

/// `run.sh` has built the programs.
pub async fn run() {
    let built = std::env::var_os("LANDING_PROGRAMS").map(PathBuf::from);
    let built = built.expect("LANDING_PROGRAMS is not set: use run.sh");
    let dir = tempfile::tempdir().unwrap();
    // A tester's directories: nested deeper than a socket's address has room for, and here
    // below a name that a shell would split.
    let run = dir.path().join("a tester's root").join("r".repeat(100));
    let (pack, scratch) = (run.join("work/artifacts/pack"), run.join("scratch/s0"));
    let artifacts = pack.join("artifacts/compile");
    for made in [&pack.join("bin"), &pack.join("tests"), &artifacts, &scratch] {
        std::fs::create_dir_all(made).unwrap();
    }
    for name in ["hgl-ai-lander", "hgl-ai-forge"] {
        std::fs::copy(built.join(name), pack.join("bin").join(name)).unwrap();
    }
    std::fs::copy(
        std::env::current_exe().unwrap(),
        pack.join("tests/integration_landing"),
    )
    .unwrap();
    // The contracts read by the packed test.
    ok(tokio::process::Command::new("sh")
        .args(["-c", "tar -cf \"$1\" contracts/*/hub.toml", "sh"])
        .arg(artifacts.join("contracts.tar"))
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")))
    .await;

    let tests: toml::Table = TESTS.parse().unwrap();
    let steps = tests["step"].as_array().unwrap();
    let step = steps.iter().find(|s| s["name"].as_str() == Some("landing"));
    let mut env = json!({"PATH": std::env::var("PATH").unwrap(), "TMPDIR": scratch});
    if let Ok(guard) = std::env::var("LANDING_GUARD") {
        env["LANDING_GUARD"] = guard.into();
    }
    // What cap starts for a step (units/tester/src/exec/launch/packed.rs). It writes one
    // byte when it is ready and runs the step once it is told to.
    let mut tester = Command::new(built.join("hgl-ai-tester"))
        .arg("--tester-exec-packed")
        .arg(&pack)
        .arg(step.unwrap()["run"].as_str().unwrap())
        .arg(env.to_string())
        .current_dir(&pack)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    tester.stdin.take().unwrap().write_all(b"run\n").unwrap();
    assert!(tester.wait().unwrap().success(), "the tester's step failed");
}
