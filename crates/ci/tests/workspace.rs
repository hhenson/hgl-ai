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
fn failed_partition_listing_keeps_the_harness_environment_private() {
    let repo = Fixture::new();
    let artifact = serde_json::json!({
        "reason":"compiler-artifact", "package_id":"demo",
        "manifest_path":repo.root().join("Cargo.toml"),
        "executable":repo.root().join("harness"),
        "target":{"kind":["lib"],"name":"hgl_ai_tree","src_path":repo.root().join("src/lib.rs")},
        "profile":{"test":true}, "fresh":false
    });
    repo.write("artifact.jsonl", &format!("{artifact}\n"));
    executable(&repo, "cargo", "#!/bin/sh\n/bin/cat artifact.jsonl\n");
    executable(
        &repo,
        "harness",
        r#"#!/bin/sh
[ "$1" = --list ] && [ "$FIXTURE_PRIVATE" = synthetic-marker ] || exit 2
exit 37
"#,
    );
    let output = repo
        .command()
        .env_clear()
        .env("PATH", repo.root())
        .env("TMPDIR", repo.root())
        .env("FIXTURE_PRIVATE", "synthetic-marker")
        .arg("test-workspace")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(!stderr.contains("synthetic-marker"));
    assert!(!stderr.contains("FIXTURE_PRIVATE"));
    assert!(
        stderr.contains("--list") && stderr.contains("37"),
        "{stderr}"
    );
}

#[test]
fn fixture_commands_time_each_run_and_stop_on_failure() {
    let repo = Fixture::new();
    repo.write("ci/fixtures.sh", include_str!("../../../ci/fixtures.sh"));
    let cargo = repo.write(
        "bin/cargo",
        r#"#!/bin/sh
if [ "$1" = run ]; then
    echo "$OMIT"
    exit "$PLAN_EXIT"
fi
[ -z "${HGL_AI_CHANGED_PATHS+x}${HGL_AI_CHANGED_ALL+x}" ] || exit 90
echo "ran $4"
exit "$TEST_EXIT"
"#,
    );
    fs::set_permissions(cargo, fs::Permissions::from_mode(0o755)).unwrap();
    let recipe = include_str!("../../../recipes/hgl-ai.toml")
        .parse::<toml::Table>()
        .unwrap();
    for name in ["git-fixtures-integration", "process-fixtures-integration"] {
        let step = recipe["step"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"].as_str() == Some(name))
            .unwrap();
        let script = step["run"].as_str().unwrap();
        let packages: Vec<_> = script
            .lines()
            .filter_map(|line| {
                line.strip_prefix("fixture cargo test --locked -p ")?
                    .split_whitespace()
                    .next()
            })
            .collect();
        assert!(!packages.is_empty());
        let run = |paths: &str, plan: &str, exit: i32| {
            let output = Command::new("sh")
                .current_dir(repo.root())
                .args(["-c", script])
                .env(
                    "PATH",
                    format!("{}:/usr/bin:/bin", repo.root().join("bin").display()),
                )
                .env("HGL_AI_CHANGED_PATHS", paths)
                .env("HGL_AI_CHANGED_ALL", paths)
                .env("OMIT", packages[0])
                .env("PLAN_EXIT", plan)
                .env("TEST_EXIT", exit.to_string())
                .output()
                .unwrap();
            let (out, err) = assert_output(output, exit, &[]);
            let ran: Vec<_> = out
                .lines()
                .filter_map(|l| l.strip_prefix("ran ").map(str::to_owned))
                .collect();
            let plans = usize::from(!paths.is_empty());
            assert_eq!(
                err.matches("elapsed_s=").count(),
                ran.len() + plans,
                "{err}"
            );
            assert_eq!(
                err.matches("fixture cargo test ").count(),
                ran.len(),
                "{err}"
            );
            ran
        };
        assert_eq!(run("", "0", 0), packages);
        assert_eq!(run("a", "1", 0), packages);
        assert_eq!(run("a", "0", 0), packages[1..]);
        assert_eq!(run("", "0", 17), packages[..1]);
    }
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

/// hgl-ai#1698 (r23): the runner runs only the chosen harnesses, and none of its children
/// (build, harness, doctest, list) sees the selection; an empty selection, as a gate step
/// and any step without an offer get, runs every harness.
#[test]
fn a_selection_chooses_harnesses_and_never_reaches_a_child() {
    let repo = Fixture::new();
    repo.write(
        "Cargo.toml",
        "[workspace]\nmembers = ['a', 'b']\nresolver = '3'\n",
    );
    let unseen = r#"
        for key in ["HGL_AI_CHANGED_PATHS", "HGL_AI_CHANGED_ALL"] {
            assert!(std::env::var_os(key).is_none(), "{key} reached a child");
        }"#;
    // Exercise the measured split with real libtest. The prefix match
    // belongs to the remainder and an ignored case must stay ignored.
    let extra = r#"
#[cfg(test)]
mod tests {
    #[test]
    fn anything_that_could_be_lost_keeps_the_tree() {}
    #[test]
    #[ignore]
    fn anything_that_could_be_lost_keeps_the_tree_too() { panic!() }
}
"#;
    for (name, lib, cases) in [("a", "a", ""), ("b", "hgl_ai_tree", extra)] {
        repo.write(
            &format!("{name}/Cargo.toml"),
            &format!("[package]\nname = '{name}'\nversion = '0.1.0'\nedition = '2024'\n[lib]\nname = '{lib}'\n"),
        );
        repo.write(
            &format!("{name}/src/lib.rs"),
            &format!(
                "/// ```\n/// {}\n/// ```\npub fn f() {{}}\n#[test]\nfn {name}_runs() {{{unseen}\n}}\n{cases}",
                unseen.replace('\n', " ")
            ),
        );
    }
    let target = repo.root().join("target");
    let configure = |cmd: &mut Command| {
        cmd.current_dir(repo.root())
            .env("CARGO_TARGET_DIR", &target)
            .env("CARGO_BUILD_BUILD_DIR", repo.root().join("intermediates"))
            .env("CARGO_TERM_COLOR", "never")
            .env_remove("HGL_AI_CHANGED_PATHS")
            .env_remove("HGL_AI_CHANGED_ALL");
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
    let skips = |paths: &str, all: &str| {
        let mut runner = repo.command();
        configure(&mut runner);
        let (stdout, _) = assert_output(
            runner
                .args(["test-workspace", "--fixture-skips"])
                .env("HGL_AI_CHANGED_PATHS", paths)
                .env("HGL_AI_CHANGED_ALL", all)
                .output()
                .unwrap(),
            0,
            &[],
        );
        stdout.trim().to_owned()
    };
    assert_eq!(skips("a/src/lib.rs", "a/src/lib.rs"), "b");
    for (paths, all) in [
        ("", ""),
        ("a/src/lib.rs", ""),
        ("a/src/lib.rs", "a/src/lib.rs Cargo.lock"),
        ("ci/fixtures.sh", "ci/fixtures.sh"),
    ] {
        assert_eq!(skips(paths, all), "");
    }
    let run = |paths: &str, all: &str| {
        let mut runner = repo.command();
        configure(&mut runner);
        runner
            .args(["test-workspace", "--verify-test-list"])
            .env("HGL_AI_CHANGED_PATHS", paths)
            .env("HGL_AI_CHANGED_ALL", all)
            .output()
            .unwrap()
    };
    let (narrowed, _) = assert_output(
        run("a/src/lib.rs", "a/src/lib.rs docs/x.md"),
        0,
        &[
            "test selection: 1 of 2 harnesses in 1 of 2 packages; changed: a; with: -",
            "test a_runs ... ok",
            "Doc-tests a",
        ],
    );
    assert!(!narrowed.contains("b_runs"), "{narrowed}");
    // Empty, as the driver gives a gate step: every harness runs.
    let (full, _) = assert_output(
        run("", ""),
        0,
        &["test a_runs ... ok", "test b_runs ... ok"],
    );
    assert!(!full.contains("test selection:"), "{full}");
    for line in [
        "test tests::anything_that_could_be_lost_keeps_the_tree ... ok",
        "test tests::anything_that_could_be_lost_keeps_the_tree_too ... ignored",
        "test b_runs ... ok",
    ] {
        assert_eq!(full.matches(line).count(), 1, "{full}");
    }
    assert_eq!(
        full.matches("Running unittests src/lib.rs").count(),
        3,
        "{full}"
    );
    // A shared input anywhere in the change: every harness runs.
    assert_output(
        run("a/src/lib.rs", "a/src/lib.rs rust-toolchain.toml"),
        0,
        &[
            "test selection: full suite: rust-toolchain.toml",
            "test a_runs ... ok",
            "test b_runs ... ok",
        ],
    );
}

#[test]
fn schedule_lists_package_dependencies_and_credits_explicit_ignores() {
    let repo = Fixture::new();
    repo.write(
        "Cargo.toml",
        r#"
[workspace]
members = ["helper"]
resolver = "3"
[package]
name = "hgl-ai-config"
version = "0.1.0"
edition = "2024"
[dependencies]
helper = { path = "helper" }
[features]
integration-tests = []
test-profile = []
"#,
    );
    repo.write(
        "helper/Cargo.toml",
        r#"
[package]
name = "helper"
version = "0.1.0"
edition = "2024"
[features]
integration-tests = ["extra"]
extra = []
"#,
    );
    repo.write(
        "helper/src/lib.rs",
        r#"
#[cfg(feature = "extra")]
#[macro_export]
macro_rules! cases { () => { #[test] fn from_dependency() {} } }
#[cfg(not(feature = "extra"))]
#[macro_export]
macro_rules! cases { () => {} }
"#,
    );
    repo.write(
        "src/lib.rs",
        r#"
helper::cases!();
#[ignore]
#[test]
fn explicit() {}
#[cfg(not(feature = "integration-tests"))]
#[ignore]
#[test]
fn default_only() {}
mod install {
    mod tests {
        #[test]
        fn test_profile_override_is_compiled_only_into_dev_builds() {}
    }
}
"#,
    );
    let recipe = r#"
[[step]]
name = "test"
platforms = ["linux", "macos"]
run = "cargo run --locked -p hgl-ai-ci -- test-workspace --message-format=json --verify-test-list"
[[step]]
name = "web"
platforms = ["linux", "macos"]
run = "npm test"
[[step]]
name = "release-profile-override-integration"
platforms = ["linux", "macos"]
run = "cargo test --locked -p hgl-ai-config --release --all-features --lib test_profile"
[[step]]
name = "explicit"
platforms = ["linux", "macos"]
run = "cargo test --locked -p hgl-ai-config --features integration-tests --lib explicit -- --ignored && cargo test --locked -p hgl-ai-config --lib default_only -- --ignored"
[[step]]
name = "dependency"
platforms = ["linux", "macos"]
run = "cargo test\t--locked -p hgl-ai-config -p helper --features integration-tests --lib -- --exact from_dependency"
"#;
    let mut cargo = Command::new("cargo");
    assert_output(
        cargo
            .current_dir(repo.root())
            .args(["generate-lockfile", "--offline"])
            .output()
            .unwrap(),
        0,
        &[],
    );
    let check = |recipe: &str| {
        repo.write("recipes/hgl-ai.toml", recipe);
        repo.command()
            .env("CARGO_TARGET_DIR", repo.root().join("target"))
            .env("CARGO_BUILD_BUILD_DIR", repo.root().join("intermediates"))
            .arg("test-schedule")
            .output()
            .unwrap()
    };
    assert_output(check(recipe), 0, &["checked recipe selections"]);
    // The app's own features stay the same. Only the dependency loses extra.
    assert_output(
        check(&recipe.replace(" -p helper", "")),
        1,
        &["dependency:", "empty test selection"],
    );
}
