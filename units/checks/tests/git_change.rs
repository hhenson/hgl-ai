//! The `change` command in git fixtures (integration tier): the base is read with git, a
//! rename counts both paths, and the rule's exit codes. v2's `crates/ci/tests/structure.rs`
//! (`handles_bootstrap_and_stale_merge_bases`, the merge-base part) and the change rule of
//! `crates/ci/tests/structure/v3_gate.rs`, moved.

mod support;

use support::{Fixture, assert_output};

/// A `main` with a unit, the kit and the contracts, and a branch for the change.
fn repo() -> Fixture {
    let repo = Fixture::new();
    repo.init();
    for path in [
        "units/tree/src/lib.rs",
        "units/cap/src/lib.rs",
        "kit/src/lib.rs",
        "contracts/README.md",
        "README.md",
    ] {
        repo.write(path, "a\n");
    }
    repo.write("kit/Cargo.toml", "a\n");
    repo.write("units/tree/Cargo.lock", "a\n");
    repo.write("units/cap/Cargo.lock", "a\n");
    repo.commit();
    repo.git(&["checkout", "-qb", "change"]);
    repo
}

fn change(repo: &Fixture, args: &[&str]) -> std::process::Output {
    repo.stage();
    repo.check("change", args)
}

#[test]
fn a_change_to_one_area_passes_against_a_branch_of_the_checkout() {
    let repo = repo();
    repo.write("units/tree/src/lib.rs", "b\n");
    assert_output(change(&repo, &["--base", "main"]), 0, &["change: pass"]);
    // Committed or not, the checkout is read against the merge base.
    repo.commit();
    assert_output(change(&repo, &["--base", "main"]), 0, &["change: pass"]);
}

#[test]
fn a_change_that_touches_two_areas_is_refused_with_the_rule_and_the_file() {
    let repo = repo();
    repo.write("units/tree/src/lib.rs", "b\n");
    repo.write("kit/src/lib.rs", "b\n");
    assert_output(
        change(&repo, &["--base", "main"]),
        3,
        &["units/tree/src/lib.rs", "one-area"],
    );
    let json = repo
        .command()
        .args(["change", "--json", "--base", "main"])
        .output()
        .unwrap();
    let (stdout, _) = assert_output(json, 3, &[]);
    let value: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(value["rules"], serde_json::json!(["one-area"]));
    assert_eq!(value["files"], serde_json::json!(["units/tree/src/lib.rs"]));
    assert_eq!(value["areas"], serde_json::json!(["kit", "units/tree"]));
}

#[test]
fn only_the_kits_dependencies_may_refresh_each_units_lock() {
    let repo = repo();
    repo.write("kit/Cargo.toml", "b\n");
    repo.write("units/tree/Cargo.lock", "b\n");
    repo.write("units/cap/Cargo.lock", "b\n");
    assert_output(change(&repo, &["--base", "main"]), 0, &["change: pass"]);
    repo.write("units/tree/src/lib.rs", "b\n");
    assert_output(change(&repo, &["--base", "main"]), 3, &["one-area"]);
    repo.git(&["checkout", "main", "--", "units/tree/src/lib.rs"]);
    repo.write("kit/src/lib.rs", "b\n");
    assert_output(change(&repo, &["--base", "main"]), 3, &["one-area"]);
}

#[test]
fn a_rename_counts_the_old_path_and_the_new() {
    let repo = repo();
    repo.write("units/tree/src/lib.rs", "a\n");
    repo.git(&["mv", "units/tree/src/lib.rs", "kit/src/moved.rs"]);
    let (stdout, _) = assert_output(
        change(&repo, &["--base", "main"]),
        3,
        &["one-area", "units/tree/src/lib.rs"],
    );
    assert!(stdout.contains("kit units/tree"), "{stdout}");
}

#[test]
fn a_path_is_judged_where_it_was_added_or_removed() {
    let repo = repo();
    repo.git(&["rm", "-q", "units/cap/src/lib.rs"]);
    assert_output(change(&repo, &["--base", "main"]), 0, &["change: pass"]);
    repo.write("units/new/src/lib.rs", "x\n");
    assert_output(change(&repo, &["--base", "main"]), 3, &["one-area"]);
    let repo = self::repo();
    repo.write("units/Bad_Name/src/lib.rs", "x\n");
    assert_output(
        change(&repo, &["--base", "main"]),
        3,
        &["unit-name", "units/Bad_Name/src/lib.rs"],
    );
}

#[test]
fn the_change_that_adds_the_checks_unit_is_exempt() {
    let repo = repo();
    repo.write("units/checks/Cargo.toml", "[package]\n");
    repo.write("contracts/checks/hub.toml", "x\n");
    repo.write("ci/v3-gate.sh", "x\n");
    assert_output(change(&repo, &["--base", "main"]), 0, &["change: pass"]);
}

/// With no `--base` the base is the merge base with `origin/main`, then `main`; a
/// reference with no merge base is an error, not a pass.
#[test]
fn the_base_is_found_as_v2_finds_it() {
    let repo = repo();
    repo.write("units/tree/src/lib.rs", "b\n");
    repo.write("kit/src/lib.rs", "b\n");
    repo.stage();
    // No origin/main: main.
    assert_output(repo.check("change", &[]), 3, &["one-area"]);
    repo.commit();
    repo.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    // origin/main is now the head itself: nothing changed against it.
    assert_output(repo.check("change", &[]), 0, &["change: pass"]);
    assert_output(
        repo.check("change", &["--base", "missing"]),
        1,
        &["no merge base with missing"],
    );
}

#[test]
fn a_bad_option_is_refused() {
    let repo = repo();
    assert_output(
        repo.check("change", &["--no-such-option"]),
        1,
        &["unknown option"],
    );
    assert_output(
        repo.check("change", &["--base"]),
        1,
        &["--base needs a value"],
    );
}

/// A base that starts with `-` is an option to git, not a revision.
#[test]
fn a_base_that_is_an_option_is_refused() {
    let repo = repo();
    assert_output(
        repo.check("change", &["--base", "--fork-point"]),
        1,
        &["not a revision"],
    );
}

#[test]
fn leading_checks_group_matches_direct_for_checkout_request_and_errors() {
    use std::io::Write;
    use std::process::Stdio;

    let repo = repo();
    repo.write("units/tree/src/lib.rs", "b\n");
    repo.stage();
    repo.assert_both_forms(
        "change",
        &["--base", "main", "--json"],
        0,
        &["\"findings\":[]"],
    );

    repo.write("kit/src/lib.rs", "b\n");
    repo.stage();
    let (stdout, _) = repo.assert_both_forms(
        "change",
        &["--base", "main", "--json"],
        3,
        &["one-area", "units/tree/src/lib.rs"],
    );
    let value: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(value["rules"], serde_json::json!(["one-area"]));
    assert_eq!(value["areas"], serde_json::json!(["kit", "units/tree"]));

    let run_stdin = |args: &[&str], body: &str| {
        let mut child = repo
            .command()
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(body.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    };

    let pass_req = r#"{"tree":{"units/tree/src/lib.rs":"b"},"base":{"units/tree/src/lib.rs":"a"}}"#;
    let direct = assert_output(
        run_stdin(&["change", "--request", "-", "--json"], pass_req),
        0,
        &["\"findings\":[]"],
    );
    let grouped = assert_output(
        run_stdin(&["checks", "change", "--request", "-", "--json"], pass_req),
        0,
        &["\"findings\":[]"],
    );
    assert_eq!(grouped, direct);

    let fail_req = r#"{"tree":{"units/tree/src/lib.rs":"b","units/cap/src/lib.rs":"b"},"base":{"units/tree/src/lib.rs":"a","units/cap/src/lib.rs":"a"}}"#;
    let direct = assert_output(
        run_stdin(&["change", "--request", "-", "--json"], fail_req),
        3,
        &["one-area", "units/tree/src/lib.rs"],
    );
    let grouped = assert_output(
        run_stdin(&["checks", "change", "--request", "-", "--json"], fail_req),
        3,
        &["one-area", "units/tree/src/lib.rs"],
    );
    assert_eq!(grouped, direct);

    // Malformed request JSON and `--root`/`--base` alongside `--request` match too.
    let direct = assert_output(
        run_stdin(&["change", "--request", "-", "--json"], "{"),
        1,
        &["reading JSON"],
    );
    let grouped = assert_output(
        run_stdin(&["checks", "change", "--request", "-", "--json"], "{"),
        1,
        &["reading JSON"],
    );
    assert_eq!(grouped, direct);

    let root = repo.root().to_str().unwrap();
    let direct = assert_output(
        run_stdin(
            &[
                "change",
                "--root",
                root,
                "--base",
                "main",
                "--request",
                "-",
                "--json",
            ],
            pass_req,
        ),
        1,
        &["a request gives the tree"],
    );
    let grouped = assert_output(
        run_stdin(
            &[
                "checks",
                "change",
                "--root",
                root,
                "--base",
                "main",
                "--request",
                "-",
                "--json",
            ],
            pass_req,
        ),
        1,
        &["a request gives the tree"],
    );
    assert_eq!(grouped, direct);

    for (args, fragment) in [
        (&["checks"][..], "usage:"),
        (&["checks", "checks"][..], "unknown command checks"),
        (
            &["checks", "checks", "change", "--root", root][..],
            "unknown command checks",
        ),
        (&["checks", "unknown"][..], "unknown command unknown"),
        (&["checks", "--root", root][..], "unknown command --root"),
        (
            &["checks", "change", "checks", "--root", root][..],
            "unknown option checks",
        ),
        (
            &["change", "checks", "--root", root][..],
            "unknown option checks",
        ),
        (&["checks", "change", "--base"][..], "--base needs a value"),
        (
            &["CHECKS", "change", "--root", root][..],
            "unknown command CHECKS",
        ),
        (
            &["checks=change", "--root", root][..],
            "unknown command checks=change",
        ),
    ] {
        assert_output(repo.command().args(args).output().unwrap(), 1, &[fragment]);
    }
}
