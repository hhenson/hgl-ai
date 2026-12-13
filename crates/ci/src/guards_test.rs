//! Exercise the CLI checks against a two-file index and an empty base.
use crate::{deployment, structure, test_sleeps, test_time, timer_loops};
use anyhow::Result;
use std::{
    fs,
    os::unix::process::ExitStatusExt,
    path::Path,
    process::{ExitStatus, Output},
};

const SOURCE: &str = "crates/demo/src/lib.rs";
const BASE: &str = "# Bridge, roles and seats ratchet (hgl-ai#1022).\n# GitHub test runner ratchet (hgl-ai#1773).\n";

pub(crate) fn git_output(_: &Path, args: &[&str]) -> Result<Output> {
    let (code, text) = match args {
        ["ls-files", "-z", "--", ..] => (0, "crates/demo/src/lib.rs\0runtime.toml\0"),
        ["grep", "-lzF", "FakeGh", ..] => (1, ""),
        ["merge-base", "HEAD", "main"] => (0, "0123456789abcdef"),
        ["show", path] if path.ends_with(":ci/structure-baseline.tsv") => (0, BASE),
        ["show", path] if path.ends_with(":ci/test-sleeps-baseline.tsv") => (0, ""),
        ["show", path] if path.ends_with(":crates/config/src/tier3-baseline.txt") => (1, ""),
        ["diff", "--find-renames", ..] => (0, ""),
        _ => panic!("unexpected git {args:?}"),
    };
    Ok(Output {
        status: ExitStatus::from_raw(code << 8),
        stdout: text.into(),
        stderr: vec![],
    })
}

fn rejects(scan: impl Fn(&Path) -> Result<u8>, path: &str, bad: &str) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("crates/demo/src")).unwrap();
    fs::create_dir(root.join("ci")).unwrap();
    fs::write(root.join("ci/structure-baseline.tsv"), BASE).unwrap();
    fs::write(root.join(SOURCE), "fn worker() {}").unwrap();
    fs::write(root.join("runtime.toml"), "enabled = true").unwrap();
    assert_eq!(scan(root).unwrap(), 0);
    fs::write(root.join(path), bad).unwrap();
    assert_eq!(scan(root).unwrap(), 1);
}

#[test]
fn deployment_rejects_an_owner_literal() {
    rejects(
        |p| deployment::run(p, false),
        "runtime.toml",
        "owner = 'new-owner'",
    );
}

#[test]
fn structure_rejects_a_new_http_client() {
    rejects(
        |p| structure::run(p, Some("main"), false),
        SOURCE,
        "fn f() { reqwest::Client::new(); }",
    );
}

#[test]
fn unit_tier_rejects_a_child_process() {
    rejects(
        |p| test_time::run(p, false),
        SOURCE,
        "#[cfg(test)]\nmod tests { fn f() { Command::new(program).spawn(); } }",
    );
}

#[test]
fn tests_reject_a_sleep() {
    rejects(
        |p| test_sleeps::run(p, Some("main"), false),
        SOURCE,
        "#[test]\nfn f() { std::thread::sleep(delay); }",
    );
}

#[test]
fn production_rejects_a_timer_loop() {
    rejects(
        |p| timer_loops::run(p, false),
        SOURCE,
        "async fn worker() { loop { tokio::time::sleep(delay).await; } }",
    );
}
