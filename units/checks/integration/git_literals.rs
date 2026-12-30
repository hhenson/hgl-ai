//! The literals command in git fixtures (integration tier): the program, run in a real
//! repository, reads its tracked files. v2's `crates/ci/tests/deployment.rs`, moved: the
//! baseline, generated-asset and provenance tests are not carried (v2's, with the baseline
//! they test); the others are. `ci/v3-literals.tsv` is read as git tracks it.

#[path = "../tests/support/mod.rs"]
mod support;

use support::{Fixture, assert_output};

const COMMAND: &str = "literals";

#[test]
fn rejects_new_classified_literals_and_names_each_occurrence() {
    let repo = Fixture::new();
    repo.init();
    repo.write(
        "units/demo/runtime.toml",
        r#"
base = "nats://primary.corp.net:4222"
peer = "PRIMARY.CORP.NET:4222"
owner = "new-owner"
recipient = "runner"
model = "vendor/custom"
branch_prefix = "vendor/"
path = "/Users/realuser/state"
address = "10.47.11.24"
port = 9444
host = "git@remote.company.io"
"#,
    );
    repo.stage();
    assert_output(
        repo.check(COMMAND, &[]),
        3,
        &[
            "units/demo/runtime.toml:2: deployment-literal: authority primary.corp.net:4222",
            "units/demo/runtime.toml:3: deployment-literal: host primary.corp.net:4222",
            "owner new-owner",
            "seat runner",
            "model vendor/custom",
            "branch vendor/",
            "home /Users/realuser/state",
            "address 10.47.11.24",
            "port 9444",
            "remote.company.io",
        ],
    );
}

#[test]
fn reads_the_tracked_files_of_v3_and_of_the_repository() {
    let repo = Fixture::new();
    repo.init();
    let source = "const HUB: &str = \"nats://runtime.corp.net\";\n";
    for path in [
        "units/demo/src/main.rs",
        "kit/src/lib.rs",
        "contracts/demo/README.md",
        "README.md",
        ".github/CODEOWNERS",
        "ci/test-run.sh",
        "docs/design.md",
        "examples/demo.toml",
        "crates/demo/src/lib.rs",
        "unitsx/src/lib.rs",
    ] {
        repo.write(path, source);
    }
    repo.stage();
    // Written after the stage: not tracked, so not read.
    repo.write("units/demo/src/untracked.rs", source);
    let (stdout, stderr) = assert_output(
        repo.check(COMMAND, &[]),
        3,
        &[
            "units/demo/src/main.rs:1",
            "kit/src/lib.rs:1",
            "contracts/demo/README.md:1",
            "README.md:1",
            ".github/CODEOWNERS:1",
            "ci/test-run.sh:1",
            "docs/design.md:1",
        ],
    );
    for left in ["crates/", "unitsx/", "examples/", "untracked"] {
        assert!(
            !stdout.contains(left) && !stderr.contains(left),
            "{stdout}{stderr}"
        );
    }
}

#[test]
fn only_a_tracked_list_exempts_a_literal() {
    let repo = Fixture::new();
    repo.init();
    let list = "ci/v3-literals.tsv";
    repo.write("docs/a.md", "nats://runtime.corp.net\n");
    repo.stage();
    repo.write(list, "docs/a.md\truntime.corp.net\tan example\n");
    let refused = ["docs/a.md:1: deployment-literal: authority runtime.corp.net"];
    assert_output(repo.check(COMMAND, &[]), 3, &refused);
    repo.git(&["add", list]);
    assert_output(repo.check(COMMAND, &[]), 0, &["literals: pass"]);
}

#[test]
fn a_clean_tree_passes_and_test_code_is_left_out() {
    let repo = Fixture::new();
    repo.init();
    repo.write(
        "units/demo/src/lib.rs",
        r###"
#[cfg(all(unix, test))]
fn test() {
    let fake = r#"nats://test.corp.net #[ ] }"#;
}
const SYNTHETIC: &str = "https://demo.example.net 192.0.2.55 /Users/example/cache";
"###,
    );
    repo.write("units/demo/examples/config.toml", "owner = 'new-owner'\n");
    repo.stage();
    assert_output(repo.check(COMMAND, &[]), 0, &["literals: pass"]);
    repo.write("units/demo/runtime.toml", "owner = 'new-owner'\n");
    repo.stage();
    assert_output(repo.check(COMMAND, &[]), 3, &["owner new-owner"]);
}

#[test]
fn the_result_names_the_rule_and_the_file() {
    let repo = Fixture::new();
    repo.init();
    repo.write("units/demo/build.py", "owner = 'new-owner'\n");
    repo.stage();
    let out = repo
        .command()
        .args([COMMAND, "--root"])
        .arg(repo.root())
        .arg("--json")
        .output()
        .unwrap();
    let (stdout, _) = assert_output(out, 3, &[]);
    let result: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(result["rules"], serde_json::json!(["deployment-literal"]));
    assert_eq!(result["files"], serde_json::json!(["units/demo/build.py"]));
    assert_eq!(result["findings"][0]["line"], 1);
}

#[test]
fn an_option_it_does_not_know_is_refused() {
    let repo = Fixture::new();
    repo.init();
    assert_output(
        repo.check(COMMAND, &["--base", "main"]),
        1,
        &["unknown option --base"],
    );
}

/// A tracked link is read as git stores it, its target's name: the host file it points
/// to is not read, and nothing of it is printed.
#[cfg(unix)]
#[test]
fn a_tracked_link_to_a_host_file_shows_none_of_the_host() {
    let repo = Fixture::new();
    repo.init();
    let outside = Fixture::new();
    let host = outside.write("host.toml", "base = \"nats://hostdata.corp.net:4222\"\n");
    std::fs::create_dir_all(repo.root().join("units/demo")).unwrap();
    std::os::unix::fs::symlink(&host, repo.root().join("units/demo/runtime.toml")).unwrap();
    repo.stage();
    let out = repo.check(COMMAND, &[]);
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!text.contains("hostdata"), "{text}");
}

#[test]
fn leading_checks_group_matches_direct_for_literals() {
    let repo = Fixture::new();
    repo.init();
    repo.write(
        "units/demo/src/lib.rs",
        "const SYNTHETIC: &str = \"https://demo.example.net\";\n",
    );
    repo.stage();
    repo.assert_both_forms("literals", &["--json"], 0, &["\"findings\":[]"]);
    repo.write("units/demo/build.py", "owner = 'new-owner'\n");
    repo.stage();
    repo.assert_both_forms(
        "literals",
        &["--json"],
        3,
        &["deployment-literal", "units/demo/build.py"],
    );
    repo.assert_both_forms(
        "literals",
        &["--base", "main", "--json"],
        1,
        &["unknown option --base"],
    );
}
