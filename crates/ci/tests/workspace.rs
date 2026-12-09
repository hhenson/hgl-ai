#![cfg(all(unix, feature = "integration-tests"))]

use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    process::Command,
};

mod support;
use support::{Fixture, assert_output};

#[test]
fn runs_warm_workspace_harnesses_with_cargo_env_then_doctests() {
    let repo = Fixture::new();
    repo.write(
        "Cargo.toml",
        "[package]\nname='demo'\nversion='0.1.0'\nedition='2024'\n",
    );
    repo.write(
        ".cargo/config.toml",
        r#"
[env]
PLAIN = "config"
FORCED = { value = "configured", force = true }
RELATIVE = { value = "fixture/../data", relative = true }
"#,
    );
    repo.write(
        "src/lib.rs",
        r#"
/// ```
/// assert_eq!(demo::answer(), 42);
/// ```
pub fn answer() -> u32 { 42 }
#[test]
fn lib_sees_config() {
    assert_eq!(std::env::var("FORCED").unwrap(), "configured");
    assert_eq!(std::env::var("PLAIN").unwrap(), "caller");
}
"#,
    );
    repo.write(
        "src/main.rs",
        "fn main() { println!(\"fixture binary\"); }\n",
    );
    let names = ["spawner", "peer_a", "peer_b", "peer_c"];
    for name in names {
        repo.write(
            &format!("tests/{name}.rs"),
            &r#"
use std::{os::unix::fs::MetadataExt, path::Path, process::Command};

#[test]
fn spawns_shared_binary() {
    let cwd = std::env::current_dir().unwrap();
    assert_eq!(Path::new(&std::env::var("CARGO_MANIFEST_DIR").unwrap()), cwd);
    assert_eq!(Path::new(&std::env::var("CARGO_MANIFEST_PATH").unwrap()), cwd.join("Cargo.toml"));
    assert_eq!(Path::new(&std::env::var("RELATIVE").unwrap()), cwd.join("data"));
    assert!(std::env::var("CARGO").is_ok());
    assert_eq!(std::env::var("FORCED").unwrap(), "configured");
    assert_eq!(std::env::var("PLAIN").unwrap(), "caller");
    let tmp = Path::new(env!("CARGO_TARGET_TMPDIR"));
    let bin = env!("CARGO_BIN_EXE_demo");
    assert_eq!(std::env::var("CARGO_BIN_EXE_demo").unwrap(), bin);
    let inode = std::fs::metadata(bin).unwrap().ino();
    for _ in 0..16 {
        assert_eq!(std::fs::metadata(bin).unwrap().ino(), inode);
        let output = Command::new(bin).output().unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"fixture binary\n");
    }
    std::fs::write(tmp.join("HARNESS.ino"), inode.to_string()).unwrap();
}
"#
            .replace("HARNESS", name),
        );
    }
    let target = repo.root().join("target");
    let intermediates = repo.root().join("intermediates");
    let configure = |cmd: &mut Command| {
        cmd.current_dir(repo.root())
            .env("CARGO_TARGET_DIR", &target)
            .env("CARGO_BUILD_BUILD_DIR", &intermediates)
            .env("CARGO_TERM_COLOR", "always")
            .env("PLAIN", "caller")
            .env("FORCED", "caller");
    };
    let mut cargo = Command::new("cargo");
    configure(&mut cargo);
    assert_output(
        cargo
            .args(["generate-lockfile", "--offline"])
            .output()
            .unwrap(),
        0,
        &[],
    );
    let mut cargo = Command::new("cargo");
    configure(&mut cargo);
    assert_output(
        cargo
            .args(["test", "--workspace", "--locked", "--no-run"])
            .output()
            .unwrap(),
        0,
        &[],
    );
    let mut runner = repo.command();
    configure(&mut runner);
    let (stdout, _) = assert_output(
        runner
            .args([
                "test-workspace",
                "--message-format=json",
                "--verify-test-list",
            ])
            .output()
            .unwrap(),
        0,
        &[
            "\"reason\":\"compiler-artifact\"",
            "\"reason\":\"build-finished\"",
            "verified ",
            "Running unittests src/lib.rs (",
            "Running tests/spawner.rs (",
            "test result: ok. 1 passed; 0 failed",
        ],
    );
    let ansi = regex::Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]").unwrap();
    let stdout = ansi.replace_all(&stdout, "");
    assert!(stdout.contains("Doc-tests demo"), "{stdout}");
    let inode = fs::metadata(target.join("debug/demo"))
        .unwrap()
        .ino()
        .to_string();
    for name in names {
        assert_eq!(
            fs::read_to_string(intermediates.join("tmp").join(format!("{name}.ino"))).unwrap(),
            inode
        );
        assert!(
            stdout.find(&format!("Running tests/{name}.rs")).unwrap()
                < stdout.find("Doc-tests demo").unwrap()
        );
    }
}

fn executable(repo: &Fixture, file: &str, script: &str) {
    let path = repo.write(file, script);
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn reports_compile_harness_and_stale_test_list_failures() {
    let repo = Fixture::new();
    let manifest = repo.write("Cargo.toml", "[package]\nname='demo'\nversion='0.1.0'\n");
    let exe = repo.root().join("harness");
    let artifact = serde_json::json!({
        "reason":"compiler-artifact", "package_id":"demo", "manifest_path":manifest,
        "executable":exe, "target":{"kind":["test"],"name":"fixture","src_path":repo.root().join("tests/fixture.rs")},
        "profile":{"test":true}, "fresh":true, "features":["sample"]
    });
    let mut duplicate = artifact.clone();
    duplicate["fresh"] = false.into();
    repo.write("artifact.jsonl", &format!("{duplicate}\n{artifact}\n"));
    executable(
        &repo,
        "harness",
        "#!/bin/sh\nif [ \"$1\" = --list ]; then echo 'warm: test'; exit 0; fi\nprintf 'test result: FAILED. 0 passed; 1 failed\\n'; exit 101\n",
    );
    executable(
        &repo,
        "bin/cargo",
        r#"#!/bin/sh
case "$*" in
  *--no-run*)
    if [ "$FIXTURE_BUILD_FAIL" = yes ]; then
      echo '{"reason":"build-finished","success":false}'
      exit 101
    fi
    cat artifact.jsonl
    ;;
  *"--test fixture --no-default-features --features sample -- --list --format terse")
    echo 'cold: test'
    ;;
  *) exit 2 ;;
esac
"#,
    );
    let mut path = vec![repo.root().join("bin")];
    path.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let path = std::env::join_paths(path).unwrap();
    let run = |args: &[&str], build_fail: &str| {
        repo.command()
            .args(["test-workspace", "--message-format=json"])
            .args(args)
            .env("PATH", &path)
            .env("FIXTURE_BUILD_FAIL", build_fail)
            .env("CARGO_TARGET_DIR", repo.root().join("target"))
            .env("CARGO_BUILD_BUILD_DIR", repo.root().join("target"))
            .output()
            .unwrap()
    };
    assert_output(run(&[], "yes"), 1, &["\"success\":false"]);
    assert_output(
        run(&[], "no"),
        1,
        &["Running tests/fixture.rs", "to rerun pass `--test fixture`"],
    );
    let (stdout, _) = assert_output(
        run(&["--verify-test-list"], "no"),
        1,
        &[
            "--- reused\n+++ cold\n@@ -1 +1 @@\n-warm: test\n+cold: test",
            "fixture: reused and cold test lists differ",
        ],
    );
    assert!(!stdout.contains("Running tests/fixture.rs"), "{stdout}");
}
