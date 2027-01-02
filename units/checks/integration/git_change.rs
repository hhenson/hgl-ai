//! The `change` command in git fixtures (integration tier): the base is read with git, a
//! rename counts both paths, and the rule's exit codes. v2's `crates/ci/tests/structure.rs`
//! (`handles_bootstrap_and_stale_merge_bases`, the merge-base part) and the change rule of
//! `crates/ci/tests/structure/v3_gate.rs`, moved.

#[path = "../tests/support/mod.rs"]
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

/// Git's own rename is a move, and a second file with the same text is a copy.
#[test]
fn a_renamed_file_is_no_copy_and_a_second_one_is() {
    let repo = repo();
    let text: String = (0..12)
        .map(|n| format!("const N{n}: u8 = {n};\n"))
        .collect();
    repo.git(&["checkout", "-q", "main"]);
    repo.write("units/tree/src/old.rs", &text);
    repo.commit();
    repo.git(&["checkout", "-qB", "change"]);
    repo.git(&["mv", "units/tree/src/old.rs", "units/tree/src/new.rs"]);
    assert_output(change(&repo, &["--base", "main"]), 0, &["change: pass"]);
    repo.write("units/tree/src/second.rs", &text);
    assert_output(
        change(&repo, &["--base", "main"]),
        3,
        &[
            "units/tree/src/second.rs:1: new-copy: 12 lines",
            "units/tree/src/new.rs:1 to 12",
        ],
    );
}

/// Both a native absolute root and the Git-discovered root must report Git names.
#[test]
fn checkout_and_contract_paths_with_spaces_keep_git_separators() {
    let repo = Fixture::with_spaces();
    repo.init();
    let file = "contracts/demo/doc.demo.v1.examples/ok/first item.json";
    repo.write(
        "contracts/demo/doc.demo.v1.schema.json",
        r#"{"type":"string"}"#,
    );
    repo.write("contracts/demo/doc.demo.v1.examples/bad/one.json", "1");
    repo.write(file, r#""first""#);
    repo.commit();
    repo.git(&["checkout", "-qb", "change"]);
    repo.write(file, r#""second""#);
    repo.stage();
    let args = ["--base", "main", "--json"];
    let (change, _) = repo.assert_both_forms("change", &args, 0, &[]);
    let change: serde_json::Value = serde_json::from_str(&change).unwrap();
    assert_eq!(change["areas"], serde_json::json!(["contracts"]));
    let direct = repo.assert_both_forms("contracts", &args, 3, &["example-changed"]);
    let discovered = repo.command().arg("contracts").args(args).output().unwrap();

    assert_eq!(assert_output(discovered, 3, &[]), direct);
    let report: serde_json::Value = serde_json::from_str(&direct.0).unwrap();
    assert_eq!(report["files"], serde_json::json!([file]));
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
fn a_refresh_takes_only_regular_files() {
    // The link is made in the index: its blob is its target's text.
    let link = |repo: &Fixture, target: &str| {
        repo.write("target", target);
        repo.git(&["add", "target"]);
        let object = repo.rev(":target");
        repo.git(&["rm", "-q", "-f", "target"]);
        let entry = format!("120000,{object},units/tree/Cargo.lock");
        repo.git(&["update-index", "--add", "--cacheinfo", &entry]);
        repo.git(&["commit", "-qm", "link"]);
        repo.git(&["checkout", "-q", "-f", "HEAD"]);
    };
    let refused = |repo: &Fixture, base: &str| {
        assert_output(
            repo.check("change", &["--base", base]),
            3,
            &["one-area", "units/tree/Cargo.lock"],
        );
    };
    let repo = repo();
    repo.write("kit/Cargo.toml", "b\n");
    repo.commit();
    link(&repo, "../cap/Cargo.lock");
    refused(&repo, "main");
    // A link that changes its target.
    let linked = repo.rev("HEAD");
    repo.write("kit/Cargo.toml", "c\n");
    repo.commit();
    link(&repo, "../../kit/Cargo.lock");
    refused(&repo, &linked);
    // A link that becomes a file.
    let linked = repo.rev("HEAD");
    repo.write("kit/Cargo.toml", "d\n");
    repo.git(&["rm", "-q", "units/tree/Cargo.lock"]);
    repo.write("units/tree/Cargo.lock", "d\n");
    repo.commit();
    refused(&repo, &linked);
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
fn a_change_that_adds_the_checks_manifest_again_is_not_exempt() {
    let repo = repo();
    repo.write("units/checks/Cargo.toml", "[package]\n");
    repo.write("contracts/checks/hub.toml", "x\n");
    assert_output(change(&repo, &["--base", "main"]), 3, &["one-area"]);
}

#[test]
fn a_unit_with_the_name_of_another_target_is_refused() {
    for name in ["kit", "contracts", "repository"] {
        let repo = repo();
        let file = format!("units/{name}/src/lib.rs");
        repo.write(&file, "x\n");
        assert_output(
            change(&repo, &["--base", "main"]),
            3,
            &["unit-name", &file, "a reserved name"],
        );
    }
}

#[test]
fn a_reserved_unit_may_be_removed_whole() {
    let repo = repo();
    repo.git(&["checkout", "-q", "main"]);
    repo.write("units/kit/a.rs", "a\n");
    repo.write("units/kit/b.rs", "b\n");
    repo.commit();
    repo.git(&["checkout", "-q", "-B", "change", "main"]);
    repo.git(&["rm", "-q", "units/kit/a.rs"]);
    let run = || repo.check("change", &["--base", "main"]);
    assert_output(run(), 3, &["unit-name", "units/kit/a.rs"]);
    // Gone from the disk is gone, staged or not.
    std::fs::remove_file(repo.root().join("units/kit/b.rs")).unwrap();
    assert_output(run(), 0, &["change: pass"]);
    // Also a file that only the index has: neither the base nor the disk does.
    let new = repo.write("units/kit/c.rs", "c\n");
    repo.git(&["add", "units/kit/c.rs"]);
    assert_output(run(), 3, &["unit-name", "units/kit/a.rs"]);
    std::fs::remove_file(new).unwrap();
    assert_output(run(), 0, &["change: pass"]);
    repo.commit();
    assert_output(run(), 0, &["change: pass"]);
}

#[test]
fn a_submodule_that_stays_keeps_a_reserved_unit() {
    let vendor = "units/kit/vendor";
    for ignored in [false, true] {
        let repo = repo();
        repo.git(&["checkout", "-q", "main"]);
        repo.write("units/kit/a.rs", "a\n");
        if ignored {
            repo.ignored_submodule(vendor);
        } else {
            repo.stage();
            repo.pin(vendor, &repo.rev("HEAD"));
            repo.git(&["commit", "-qm", "submodule"]);
        }
        repo.git(&["checkout", "-q", "-B", "change", "main"]);
        repo.git(&["rm", "-q", "units/kit/a.rs"]);
        let run = || repo.check("change", &["--base", "main"]);
        assert_output(run(), 3, &["unit-name", "units/kit/a.rs"]);
        std::fs::remove_dir(repo.root().join(vendor)).unwrap();
        assert_output(run(), 0, &["change: pass"]);
    }
}

/// `repo`, with a submodule in the kit whose changes git is told not to show.
fn vendored() -> Fixture {
    let repo = repo();
    repo.git(&["checkout", "-q", "main"]);
    repo.ignored_submodule("kit/vendor");
    repo.git(&["checkout", "-q", "-B", "change", "main"]);
    repo
}

#[test]
fn a_pin_of_an_ignored_submodule_is_a_change_of_its_area() {
    let repo = vendored();
    let run = || repo.check("change", &["--base", "main", "--json"]);
    repo.pin("kit/vendor", &repo.rev("main"));
    // Staged, then committed.
    assert_output(run(), 0, &["\"areas\":[\"kit\"]"]);
    repo.git(&["commit", "-qm", "pin"]);
    assert_output(run(), 0, &["\"areas\":[\"kit\"]"]);
    repo.write("units/tree/src/lib.rs", "b\n");
    repo.commit();
    assert_output(
        run(),
        3,
        &[
            "one-area",
            "units/tree/src/lib.rs",
            "touches kit units/tree",
        ],
    );
}

#[test]
fn a_batch_counts_the_pin_of_an_ignored_submodule() {
    let refused = |repo: &Fixture, why: &str| {
        assert_output(
            repo.check("change", &["--base", "main"]),
            3,
            &["one-area", why],
        );
    };
    // In a member.
    let repo = vendored();
    repo.git(&["checkout", "-q", "-b", "pr-11"]);
    repo.write("units/tree/src/lib.rs", "b\n");
    repo.stage();
    repo.pin("kit/vendor", &repo.rev("main"));
    repo.git(&["commit", "-qm", "both"]);
    repo.git(&["checkout", "-q", "change"]);
    repo.merge_member(11);
    let named = format!(
        "batch member #11 at {} alone touches kit units/tree",
        repo.rev("pr-11")
    );
    refused(&repo, &named);
    // In no member: staged over the batch, then in the tree that a merge records.
    let repo = vendored();
    repo.pull_request(11, "main", &[("units/tree/src/lib.rs", "b\n")]);
    repo.merge_member(11);
    assert_output(
        repo.check("change", &["--base", "main"]),
        0,
        &["change: pass"],
    );
    repo.pin("kit/vendor", &repo.rev("main"));
    refused(&repo, "the checkout changes kit/vendor");
    repo.git(&["commit", "-q", "--amend", "--no-edit"]);
    refused(&repo, "the merge of member #11 has tree");
}

/// Two names that are no UTF-8 and read the same as text. Linux alone takes such a name on
/// each of its file systems.
#[cfg(target_os = "linux")]
#[test]
fn a_reserved_unit_is_found_by_a_file_whose_name_is_no_text() {
    use std::{ffi::OsStr, fs, os::unix::ffi::OsStrExt};

    let repo = repo();
    let dir = repo.root().join("units/kit");
    fs::create_dir(&dir).unwrap();
    let [one, two] = [b"\xfe", b"\xff"].map(|name| dir.join(OsStr::from_bytes(name)));
    fs::write(&one, "a\n").unwrap();
    fs::write(&two, "b\n").unwrap();
    repo.stage();
    let run = || repo.check("change", &["--base", "main"]);
    assert_output(run(), 3, &["unit-name", "a reserved name"]);
    // One goes from the disk, and the other stays.
    fs::remove_file(&one).unwrap();
    assert_output(run(), 3, &["unit-name", "a reserved name"]);
}

/// How a native caller reads a run (README.md, "The native selection"): the one target
/// that it may run, or none. `units` are those that the caller's own policy serves.
fn selected(run: &std::process::Output, units: &[&str]) -> Option<String> {
    if run.status.code() != Some(0) {
        return None;
    }
    let value: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap();
    let areas: Vec<&str> = value["areas"]
        .as_array()?
        .iter()
        .map(|area| area.as_str().unwrap())
        .collect();
    let served = |area: &&str| {
        area.strip_prefix("units/")
            .is_some_and(|unit| units.contains(&unit))
    };
    match areas.as_slice() {
        [one] if ["kit", "contracts"].contains(one) || served(one) => Some((*one).to_owned()),
        ["kit", locks @ ..] if !locks.is_empty() && locks.iter().all(served) => Some("kit".into()),
        _ => None,
    }
}

/// The tree of `head` as one commit on `onto`, which is what a native caller judges.
fn project(repo: &Fixture, head: &str, onto: &str) {
    let head = repo.rev(head);
    repo.git(&["checkout", "-q", "--detach", onto]);
    repo.git(&["read-tree", "-u", "--reset", &head]);
    repo.git(&["commit", "-q", "--allow-empty", "-m", "projected"]);
}

/// The selection of what is committed on `change`, projected onto `onto`.
fn select(repo: &Fixture, onto: &str) -> Option<String> {
    project(repo, "change", onto);
    selected(
        &repo.check("change", &["--json", "--base", onto]),
        &["tree", "cap"],
    )
}

#[test]
fn a_native_caller_runs_one_served_target() {
    // Each change by the files it writes, or removes where there is no text.
    type Files<'a> = &'a [(&'a str, Option<&'a str>)];
    let b = Some("b\n");
    let cases: &[(Files, Option<&str>)] = &[
        (&[("units/tree/src/lib.rs", b)], Some("units/tree")),
        (&[("units/cap/src/lib.rs", None)], Some("units/cap")),
        (&[("kit/src/lib.rs", b)], Some("kit")),
        (&[("contracts/README.md", b)], Some("contracts")),
        // An example alone is the contracts'.
        (
            &[(
                "contracts/builder/file.builder.recipe.v1.examples/ok/x.json",
                b,
            )],
            Some("contracts"),
        ),
        // The kit's dependencies with the units' locks, the one case of several areas.
        (
            &[
                ("kit/Cargo.toml", b),
                ("units/tree/Cargo.lock", b),
                ("units/cap/Cargo.lock", b),
            ],
            Some("kit"),
        ),
        // No change, a path of the rest, and a unit that the caller does not serve.
        (&[], None),
        (&[("README.md", b)], None),
        (&[("units/new/src/lib.rs", b)], None),
        (&[("units/repository/src/lib.rs", b)], None),
        // What does not go with the kit's dependencies.
        (
            &[
                ("kit/Cargo.toml", b),
                ("units/tree/Cargo.lock", b),
                ("units/tree/src/lib.rs", b),
            ],
            None,
        ),
        (
            &[("kit/Cargo.toml", b), ("units/ghost/Cargo.lock", b)],
            None,
        ),
        (
            &[("kit/Cargo.toml", b), ("units/cap/Cargo.lock", None)],
            None,
        ),
        (
            &[("kit/Cargo.toml", None), ("units/tree/Cargo.lock", b)],
            None,
        ),
        // A recipe and an example cross areas.
        (
            &[
                ("recipes/a.toml", b),
                (
                    "contracts/builder/file.builder.recipe.v1.examples/ok/x.json",
                    b,
                ),
            ],
            None,
        ),
        (&[("recipes/a.toml", b), ("units/tree/src/lib.rs", b)], None),
        (
            &[("units/checks/Cargo.toml", b), ("kit/src/lib.rs", b)],
            None,
        ),
    ];
    for (files, want) in cases {
        let repo = repo();
        for (path, text) in *files {
            match text {
                Some(text) => drop(repo.write(path, text)),
                None => repo.git(&["rm", "-q", path]),
            }
        }
        repo.commit();
        assert_eq!(select(&repo, "main").as_deref(), *want, "{files:?}");
    }
}

#[test]
fn a_recipe_and_a_contract_example_touch_two_areas() {
    let repo = repo();
    repo.write("recipes/a.toml", "b\n");
    repo.write(
        "contracts/builder/file.builder.recipe.v1.examples/ok/x.json",
        "b\n",
    );
    assert_output(
        change(&repo, &["--base", "main"]),
        3,
        &["one-area", "recipes/a.toml", "contracts other"],
    );
}

#[test]
fn a_rename_across_areas_selects_nothing_in_either_direction() {
    for (old, new) in [
        ("units/tree/src/lib.rs", "kit/src/moved.rs"),
        ("kit/src/lib.rs", "units/tree/src/moved.rs"),
    ] {
        let repo = repo();
        repo.git(&["mv", old, new]);
        repo.commit();
        assert_eq!(select(&repo, "main"), None, "{old} to {new}");
        let run = repo.check("change", &["--json", "--base", "main"]);
        let (stdout, _) = assert_output(run, 3, &["one-area"]);
        let value: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(value["areas"], serde_json::json!(["kit", "units/tree"]));
    }
}

/// Ready judges the head from where it left main, and the gate the merge tree on main as it
/// is. A predecessor of another area is no part of either.
#[test]
fn the_base_that_is_given_decides_the_selection() {
    let repo = repo();
    repo.write("units/tree/src/lib.rs", "b\n");
    repo.commit();
    repo.git(&["checkout", "-q", "main"]);
    repo.write("kit/src/lib.rs", "main\n");
    repo.commit();
    let left = repo.rev("main~1");
    assert_eq!(select(&repo, &left).as_deref(), Some("units/tree"));
    // The head's own tree on the moved main takes main's change back.
    assert_eq!(select(&repo, "main"), None);
    repo.git(&["checkout", "-q", "change"]);
    repo.git(&["merge", "-q", "-m", "Merge main", "main"]);
    assert_eq!(select(&repo, "main").as_deref(), Some("units/tree"));

    let repo = self::repo();
    repo.pull_request(11, "main", &[("contracts/README.md", "b\n")]);
    repo.git(&["checkout", "-q", "-B", "change", "pr-11"]);
    repo.write("units/tree/src/lib.rs", "b\n");
    repo.commit();
    assert_eq!(select(&repo, "main"), None);
    assert_eq!(select(&repo, "pr-11").as_deref(), Some("units/tree"));
    // A base that cannot be read is no selection, and no other base takes its place.
    let run = repo.check("change", &["--json", "--base", "missing"]);
    assert_eq!(run.status.code(), Some(1));
    assert_eq!(selected(&run, &["tree"]), None);
}

/// The members of a batch may give the kit and a unit too, by commits that the head's
/// author wrote. A caller that judges one commit of its own reads none of them.
#[test]
fn neither_a_commit_subject_nor_the_environment_replaces_the_diff() {
    let repo = repo();
    repo.pull_request(11, "main", &[("kit/src/lib.rs", "b\n")]);
    repo.pull_request(12, "main", &[("units/tree/src/lib.rs", "b\n")]);
    repo.merge_member(11);
    repo.merge_member(12);
    assert_output(
        repo.check("change", &["--base", "main"]),
        0,
        &["change: pass"],
    );
    assert_eq!(select(&repo, "main"), None);
    let run = repo
        .command()
        .args(["change", "--json", "--base", "main"])
        .env("HGL_AI_CHANGED_ALL", "units/tree/src/lib.rs")
        .output()
        .unwrap();
    assert_output(run, 3, &["one-area"]);
}

/// Three pull requests of one area each, merged on `change` as one batch.
fn batch() -> Fixture {
    let repo = repo();
    repo.pull_request(11, "main", &[("contracts/README.md", "b\n")]);
    repo.pull_request(12, "main", &[("kit/src/lib.rs", "b\n")]);
    repo.pull_request(13, "main", &[("units/tree/src/lib.rs", "b\n")]);
    for pr in [11, 12, 13] {
        repo.merge_member(pr);
    }
    repo
}

#[test]
fn a_batch_may_cross_areas_where_each_member_keeps_one() {
    let repo = batch();
    let (stdout, _) = assert_output(
        repo.check("change", &["--base", "main", "--json"]),
        0,
        &["\"findings\":[]"],
    );
    let value: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(
        value["areas"],
        serde_json::json!(["contracts", "kit", "units/tree"])
    );
    // The batch tool's subject states no head.
    repo.git(&["commit", "-q", "--amend", "-m", "Batch 7: merge #13"]);
    assert_output(
        repo.check("change", &["--base", "main"]),
        0,
        &["change: pass"],
    );
}

/// A gate build checks out the base, which may have moved, and merges the batch onto it.
#[test]
fn a_batch_is_read_through_the_merge_that_a_gate_build_makes() {
    let repo = batch();
    repo.git(&["checkout", "-q", "main"]);
    repo.write("README.md", "moved\n");
    repo.commit();
    repo.git(&["checkout", "-q", "--detach", "main"]);
    repo.git(&["merge", "-q", "-m", "Build merge of a onto b", "change"]);
    assert_output(
        repo.check("change", &["--base", "main"]),
        0,
        &["change: pass"],
    );
    // An edit in that merge is in no member.
    repo.write("units/cap/src/lib.rs", "b\n");
    repo.stage();
    repo.git(&["commit", "-q", "--amend", "--no-edit"]);
    assert_output(
        repo.check("change", &["--base", "main"]),
        3,
        &["one-area", "is no batch", "the merge of the batch has tree"],
    );
}

/// A member that is stacked on another is judged by what it adds to it.
#[test]
fn a_member_stacked_on_another_is_judged_by_its_own_change() {
    let repo = repo();
    repo.pull_request(11, "main", &[("contracts/README.md", "b\n")]);
    repo.pull_request(12, "pr-11", &[("units/tree/src/lib.rs", "b\n")]);
    repo.merge_member(11);
    repo.merge_member(12);
    assert_output(
        repo.check("change", &["--base", "main"]),
        0,
        &["change: pass"],
    );
    // Without the first, the second brings both areas.
    let repo = self::repo();
    repo.pull_request(11, "main", &[("contracts/README.md", "b\n")]);
    repo.pull_request(12, "pr-11", &[("units/tree/src/lib.rs", "b\n")]);
    repo.merge_member(12);
    assert_output(
        repo.check("change", &["--base", "main"]),
        3,
        &["member #12"],
    );
}

#[test]
fn a_member_that_alone_crosses_areas_is_refused_by_its_number() {
    let repo = repo();
    repo.pull_request(11, "main", &[("contracts/README.md", "b\n")]);
    let head = repo.pull_request(
        12,
        "main",
        &[("kit/src/lib.rs", "b\n"), ("units/cap/src/lib.rs", "b\n")],
    );
    repo.merge_member(11);
    repo.merge_member(12);
    let named = format!("batch member #12 at {head} alone touches kit units/cap");
    let (stdout, stderr) = assert_output(
        repo.check("change", &["--base", "main"]),
        3,
        &["units/cap/src/lib.rs", "one-area", &named],
    );
    assert!(!format!("{stdout}{stderr}").contains("#11"), "{stdout}");
}

#[test]
fn a_change_is_no_batch_without_members_that_add_up_to_it() {
    let refused = |repo: &Fixture, why: &str| {
        assert_output(
            repo.check("change", &["--base", "main"]),
            3,
            &["one-area", why],
        );
    };
    // The subject alone, on an ordinary commit.
    let repo = repo();
    repo.write("kit/src/lib.rs", "b\n");
    repo.write("units/tree/src/lib.rs", "b\n");
    repo.stage();
    repo.git(&["commit", "-qm", "Batch: merge #11"]);
    refused(&repo, "names #11 and merges no head");
    // Merges that do not name a member.
    let repo = self::repo();
    repo.pull_request(11, "main", &[("kit/src/lib.rs", "b\n")]);
    repo.pull_request(12, "main", &[("units/tree/src/lib.rs", "b\n")]);
    repo.git(&["merge", "-q", "--no-ff", "-m", "Merge one", "pr-11"]);
    repo.git(&["merge", "-q", "--no-ff", "-m", "Merge two", "pr-12"]);
    refused(&repo, "this one touches kit units/tree");
    // A commit of the change's own below a member.
    let repo = self::repo();
    repo.pull_request(11, "main", &[("kit/src/lib.rs", "b\n")]);
    repo.write("units/tree/src/lib.rs", "b\n");
    repo.commit();
    repo.merge_member(11);
    refused(&repo, "is not the merge of a member");
    // A head that is not the one it merges.
    let repo = batch();
    let subject = format!("Batch: merge #13 at {}", repo.rev("pr-12"));
    repo.git(&["commit", "-q", "--amend", "-m", &subject]);
    refused(&repo, "names another head of #13");
    // An edit in a member's merge, in an area that some member touches.
    let repo = batch();
    repo.write("kit/src/more.rs", "b\n");
    repo.stage();
    repo.git(&["commit", "-q", "--amend", "--no-edit"]);
    refused(&repo, "the merge of member #13 has tree");
    // An edit that is in no commit.
    let repo = batch();
    repo.write("kit/src/lib.rs", "c\n");
    refused(&repo, "the checkout changes kit/src/lib.rs");
}

/// No batch lands with a resolved conflict, also where the whole keeps one area.
#[test]
fn a_member_that_does_not_merge_cleanly_is_refused() {
    let refused = |repo: &Fixture| {
        assert_output(
            repo.check("change", &["--base", "main"]),
            3,
            &["one-area", "member #12 does not merge cleanly; rebase it"],
        );
    };
    // One text, and a file where the other has a directory.
    for (one, two) in [("kit/src/lib.rs", "kit/src/lib.rs"), ("kit/x", "kit/x/y")] {
        let repo = repo();
        repo.pull_request(11, "main", &[(one, "b\n")]);
        repo.pull_request(12, "main", &[(two, "c\n")]);
        repo.merge_member(11);
        repo.git(&["merge", "-q", "-s", "ours", "--no-commit", "pr-12"]);
        repo.git(&["commit", "-qm", "Batch: merge #12"]);
        refused(&repo);
    }
    // Clean in the batch, where an earlier member takes back what main changed, and not
    // alone on the base.
    let repo = repo();
    repo.pull_request(12, "main", &[("kit/src/lib.rs", "b\n")]);
    repo.git(&["checkout", "-q", "main"]);
    repo.write("kit/src/lib.rs", "main\n");
    repo.commit();
    repo.pull_request(11, "main", &[("kit/src/lib.rs", "a\n")]);
    repo.git(&["checkout", "-q", "-B", "change", "main"]);
    repo.merge_member(11);
    repo.merge_member(12);
    refused(&repo);
}

/// Each member keeps the rule even where the change as a whole does: another member may
/// revert what it brought. A member that adds the checks manifest exempts no other.
#[test]
fn a_member_that_crosses_areas_is_refused_where_the_whole_passes() {
    let repo = repo();
    let both = [("kit/src/lib.rs", "b\n"), ("units/tree/src/lib.rs", "b\n")];
    repo.pull_request(11, "main", &both);
    repo.pull_request(12, "pr-11", &[("kit/src/lib.rs", "a\n")]);
    repo.merge_member(11);
    repo.merge_member(12);
    assert_output(
        repo.check("change", &["--base", "main"]),
        3,
        &["member #11", "alone touches kit units/tree"],
    );
    let repo = self::repo();
    repo.pull_request(11, "main", &[("units/checks/Cargo.toml", "b\n")]);
    repo.pull_request(12, "main", &both);
    repo.merge_member(11);
    repo.merge_member(12);
    assert_output(
        repo.check("change", &["--base", "main"]),
        3,
        &["member #12", "alone touches kit units/tree"],
    );
}

/// Each member keeps `unit-name` too, where a later one takes the directory away again. The
/// one that removes it is not refused.
#[test]
fn a_member_that_adds_a_reserved_unit_is_refused_where_the_whole_passes() {
    let repo = repo();
    let head = repo.pull_request(11, "main", &[("units/kit/src/lib.rs", "b\n")]);
    repo.git(&["checkout", "-q", "-b", "pr-12", "pr-11"]);
    repo.git(&["rm", "-q", "units/kit/src/lib.rs"]);
    repo.commit();
    repo.git(&["checkout", "-q", "change"]);
    repo.merge_member(11);
    repo.merge_member(12);
    let named = format!("batch member #11 at {head} alone");
    let (stdout, stderr) = assert_output(
        repo.check("change", &["--base", "main"]),
        3,
        &["unit-name", "units/kit/src/lib.rs", &named],
    );
    assert!(!format!("{stdout}{stderr}").contains("#12"), "{stdout}");
}

/// A claim to be a batch that its commits do not prove is refused where the whole keeps one
/// area too: that may be a member's change that another reverts.
#[test]
fn an_unproved_batch_is_refused_where_the_whole_passes() {
    let batch = || {
        let repo = repo();
        let both = [("kit/src/lib.rs", "b\n"), ("units/tree/src/lib.rs", "b\n")];
        repo.pull_request(11, "main", &both);
        repo.pull_request(12, "pr-11", &[("kit/src/lib.rs", "a\n")]);
        repo.merge_member(11);
        repo.merge_member(12);
        repo
    };
    let refused = |repo: &Fixture, why: &str| {
        assert_output(
            repo.check("change", &["--base", "main"]),
            3,
            &["one-area", "touches units/tree and is no batch", why],
        );
    };
    // A head that the subject gives in part.
    let repo = batch();
    let subject = format!("Batch: merge #12 at {}", &repo.rev("pr-12")[..12]);
    repo.git(&["commit", "-q", "--amend", "-m", &subject]);
    refused(&repo, "names another head of #12");
    // A commit of the change's own, over the members.
    let repo = batch();
    repo.write("units/tree/src/lib.rs", "c\n");
    repo.commit();
    refused(&repo, "is not the merge of a member");
    // Members that change nothing together.
    let repo = self::repo();
    repo.pull_request(11, "main", &[("kit/src/lib.rs", "b\n")]);
    repo.pull_request(12, "pr-11", &[("kit/src/lib.rs", "a\n")]);
    repo.merge_member(11);
    repo.merge_member(12);
    repo.git(&["commit", "-q", "--amend", "-m", "Batch: merge #12 at 0"]);
    assert_output(
        repo.check("change", &["--base", "main"]),
        3,
        &["one-area", "is no batch"],
    );
}

/// Two members that share a commit which has not landed each bring it: the one merged first
/// does not take it out of the other's diff.
#[test]
fn a_commit_that_two_members_share_is_in_each_ones_change() {
    let repo = repo();
    repo.pull_request(1, "main", &[("kit/src/lib.rs", "b\n")]);
    repo.pull_request(11, "pr-1", &[("kit/src/more.rs", "b\n")]);
    repo.pull_request(12, "pr-1", &[("units/tree/src/lib.rs", "b\n")]);
    repo.merge_member(11);
    repo.merge_member(12);
    let (stdout, stderr) = assert_output(
        repo.check("change", &["--base", "main"]),
        3,
        &["member #12", "alone touches kit units/tree"],
    );
    assert!(!format!("{stdout}{stderr}").contains("#11"), "{stdout}");
}

/// A stacked member that merged a newer main does not bring main's changes.
#[test]
fn a_stacked_member_that_merged_main_is_judged_by_its_own_change() {
    let repo = repo();
    repo.pull_request(11, "main", &[("contracts/README.md", "b\n")]);
    repo.pull_request(12, "pr-11", &[("units/tree/src/lib.rs", "b\n")]);
    repo.git(&["checkout", "-q", "main"]);
    repo.write("kit/src/lib.rs", "main\n");
    repo.commit();
    repo.git(&["checkout", "-q", "pr-12"]);
    repo.git(&["merge", "-q", "-m", "Merge main", "main"]);
    repo.git(&["checkout", "-q", "-B", "change", "main"]);
    repo.merge_member(11);
    repo.merge_member(12);
    assert_output(
        repo.check("change", &["--base", "main"]),
        0,
        &["change: pass"],
    );
}

/// A member stacked on a pull request that has landed since, and that merged main before that
/// landing, left the base at two commits. Neither holds the other, so either alone would
/// charge the member with a change of the base (hgl-ai#3228, #3300).
#[test]
fn a_member_stacked_on_a_landed_change_is_judged_by_its_own_change() {
    // The landed change and main's own, both ways: git may print either merge base first.
    for (landed, moved) in [
        ("contracts/README.md", "kit/src/lib.rs"),
        ("kit/src/lib.rs", "contracts/README.md"),
    ] {
        let repo = repo();
        repo.pull_request(11, "main", &[(landed, "b\n")]);
        repo.pull_request(12, "pr-11", &[("units/tree/src/lib.rs", "b\n")]);
        repo.git(&["checkout", "-q", "main"]);
        repo.write(moved, "main\n");
        repo.commit();
        repo.git(&["checkout", "-q", "pr-12"]);
        repo.git(&["merge", "-q", "-m", "Merge main", "main"]);
        repo.git(&["checkout", "-q", "main"]);
        repo.git(&["merge", "-q", "--no-ff", "-m", "Land #11", "pr-11"]);
        repo.git(&["checkout", "-q", "-B", "change", "main"]);
        repo.merge_member(12);
        assert_output(
            repo.check("change", &["--base", "main"]),
            0,
            &["change: pass"],
        );
        // One more line in the landed file is the member's own.
        repo.git(&["checkout", "-q", "pr-12"]);
        repo.write(landed, "b\nc\n");
        repo.commit();
        repo.git(&["checkout", "-q", "-B", "change", "main"]);
        repo.merge_member(12);
        let area = landed.split('/').next().unwrap();
        assert_output(
            repo.check("change", &["--base", "main"]),
            3,
            &[
                "one-area",
                "batch member #12",
                &format!("alone touches {area} units/tree"),
            ],
        );
    }
}

/// The two commits at which a member left the base may conflict, where the landing and the
/// member resolved them alike. The member merges cleanly, and the resolution is its own.
#[test]
fn a_member_whose_merge_bases_conflict_is_judged_with_its_resolution() {
    let resolved = |file: &str, own: &str| {
        let repo = repo();
        repo.pull_request(11, "main", &[(file, "b\n")]);
        repo.pull_request(12, "pr-11", &[(own, "b\n")]);
        repo.git(&["checkout", "-q", "main"]);
        repo.write(file, "main\n");
        repo.commit();
        let main = repo.rev("main");
        for (branch, other) in [("pr-12", main.as_str()), ("main", "pr-11")] {
            repo.git(&["checkout", "-q", branch]);
            repo.git(&["merge", "-q", "-s", "ours", "--no-commit", other]);
            repo.write(file, "both\n");
            repo.commit();
        }
        repo.git(&["checkout", "-q", "-B", "change", "main"]);
        repo.merge_member(12);
        repo
    };
    let repo = resolved("units/tree/src/lib.rs", "units/tree/src/more.rs");
    assert_output(
        repo.check("change", &["--base", "main"]),
        0,
        &["change: pass"],
    );
    let repo = resolved("kit/src/lib.rs", "units/tree/src/lib.rs");
    assert_output(
        repo.check("change", &["--base", "main"]),
        3,
        &["member #12", "alone touches kit units/tree"],
    );
}

/// Main moved one of a member's two files to another unit: git merges both edits, and the
/// member then changes two units.
#[test]
fn a_member_is_judged_where_its_files_are_on_the_base() {
    let text = |name: &str, end: &str| {
        let lines: String = (0..20).map(|n| format!("{name} {n}\n")).collect();
        format!("{lines}{end}")
    };
    let repo = repo();
    repo.git(&["checkout", "-q", "main"]);
    repo.write("units/tree/src/one.rs", &text("one", ""));
    repo.write("units/tree/src/two.rs", &text("two", ""));
    repo.commit();
    let (one, two) = (text("one", "b\n"), text("two", "b\n"));
    repo.pull_request(
        11,
        "main",
        &[
            ("units/tree/src/one.rs", &one),
            ("units/tree/src/two.rs", &two),
        ],
    );
    repo.git(&["checkout", "-q", "-B", "change", "main"]);
    repo.merge_member(11);
    let pass = || repo.check("change", &["--base", "main"]);
    assert_output(pass(), 0, &["change: pass"]);
    repo.git(&["checkout", "-q", "main"]);
    repo.git(&["mv", "units/tree/src/two.rs", "units/cap/src/two.rs"]);
    repo.commit();
    repo.git(&["checkout", "-q", "--detach", "main"]);
    repo.git(&["merge", "-q", "-m", "Build merge of a onto b", "change"]);
    assert_output(
        repo.check("change", &["--base", "main"]),
        3,
        &[
            "member #11",
            "merged onto the base touches units/cap units/tree",
        ],
    );
}

/// A builder's sandbox does not let a step write into the checkout's object store, and the
/// replayed merges are objects that the checkout does not have. A privileged runner writes
/// there whatever the modes say, so the store must also hold what it held.
#[cfg(unix)]
#[test]
fn a_batch_is_read_where_the_object_store_is_read_only() {
    use std::{
        collections::BTreeSet,
        fs,
        os::unix::fs::PermissionsExt,
        path::{Path, PathBuf},
    };

    fn set_dirs(dir: &Path, mode: u32) {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                set_dirs(&entry.path(), mode);
            }
        }
        fs::set_permissions(dir, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn held(dir: &Path) -> BTreeSet<PathBuf> {
        let mut paths = BTreeSet::new();
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                paths.extend(held(&entry.path()));
            }
            paths.insert(entry.path());
        }
        paths
    }

    let repo = repo();
    repo.pull_request(11, "main", &[("contracts/README.md", "b\n")]);
    repo.pull_request(12, "pr-11", &[("units/tree/src/lib.rs", "b\n")]);
    repo.merge_member(11);
    repo.merge_member(12);
    // Main moves, so each member merged onto it is a new tree, and the second's base there
    // a new commit.
    repo.git(&["checkout", "-q", "main"]);
    repo.write("README.md", "moved\n");
    repo.commit();
    repo.git(&["checkout", "-q", "--detach", "main"]);
    repo.git(&["merge", "-q", "-m", "Build merge of a onto b", "change"]);
    let objects = repo.root().join(".git/objects");
    let before = held(&objects);
    set_dirs(&objects, 0o555);
    let out = repo.check("change", &["--base", "main"]);
    set_dirs(&objects, 0o755);
    assert_output(out, 0, &["change: pass"]);
    assert_eq!(held(&objects), before);
}

/// A later member's merge attribute does not make a conflict of an earlier merge.
#[test]
fn a_merge_is_replayed_with_the_attributes_that_it_was_made_with() {
    let lines = |first: &str, last: &str| {
        let middle: String = (0..20).map(|n| format!("{n}\n")).collect();
        format!("{first}\n{middle}{last}\n")
    };
    let repo = repo();
    repo.git(&["checkout", "-q", "main"]);
    repo.write("kit/src/lib.rs", &lines("a", "a"));
    repo.commit();
    repo.pull_request(11, "main", &[("kit/src/lib.rs", &lines("b", "a"))]);
    repo.pull_request(12, "main", &[("kit/src/lib.rs", &lines("a", "b"))]);
    repo.pull_request(13, "main", &[(".gitattributes", "kit/src/lib.rs -merge\n")]);
    let batch = |edit: Option<&str>| {
        repo.git(&["checkout", "-q", "-B", "change", "main"]);
        repo.merge_member(11);
        repo.merge_member(12);
        if let Some(text) = edit {
            repo.write("kit/src/lib.rs", text);
            repo.stage();
            repo.git(&["commit", "-q", "--amend", "--no-edit"]);
        }
        repo.merge_member(13);
        repo.check("change", &["--base", "main"])
    };
    assert_output(batch(None), 0, &["change: pass"]);
    assert_output(
        batch(Some(&lines("b", "c"))),
        3,
        &["the merge of member #12 has tree"],
    );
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

#[test]
fn health_reports_git_one_area_and_schemas_in_both_forms() {
    use std::io::Write;
    use std::process::Stdio;

    let repo = Fixture::new();
    let mut contracts = hgl_ai_kit::testing::player::Contracts::built().unwrap();

    let direct_json = assert_output(
        repo.command().args(["health", "--json"]).output().unwrap(),
        0,
        &[],
    );
    let grouped_json = assert_output(
        repo.command()
            .args(["checks", "health", "--json"])
            .output()
            .unwrap(),
        0,
        &[],
    );
    assert_eq!(grouped_json, direct_json);
    let value: serde_json::Value = serde_json::from_str(&direct_json.0).unwrap();
    let errors = contracts.check("health.v1", &value);
    assert!(errors.is_empty(), "{errors:?}: {value}");
    assert_eq!(value["unit"], "checks");
    let checks = value["checks"].as_array().unwrap();
    assert_eq!(checks.len(), 3);
    for (i, name) in ["git", "one-area", "schemas"].into_iter().enumerate() {
        assert_eq!(checks[i]["name"], name);
        assert_eq!(checks[i]["level"], "ok");
    }

    let direct_text = assert_output(
        repo.command().args(["health"]).output().unwrap(),
        0,
        &[
            "ok   git:",
            "ok   one-area: 0 exception row(s)",
            "ok   schemas:",
        ],
    );
    let grouped_text = assert_output(
        repo.command().args(["checks", "health"]).output().unwrap(),
        0,
        &["ok   git:", "ok   one-area:", "ok   schemas:"],
    );
    assert_eq!(grouped_text, direct_text);

    // Missing `git` on PATH fails the `git` check while keeping `one-area` and `schemas` ok.
    let empty_path = tempfile::tempdir().unwrap();
    let direct_missing = assert_output(
        repo.command()
            .env("PATH", empty_path.path())
            .args(["health", "--json"])
            .output()
            .unwrap(),
        1,
        &["a check failed"],
    );
    let grouped_missing = assert_output(
        repo.command()
            .env("PATH", empty_path.path())
            .args(["checks", "health", "--json"])
            .output()
            .unwrap(),
        1,
        &["a check failed"],
    );
    assert_eq!(grouped_missing, direct_missing);
    let missing_val: serde_json::Value = serde_json::from_str(&direct_missing.0).unwrap();
    let errors = contracts.check("health.v1", &missing_val);
    assert!(errors.is_empty(), "{errors:?}: {missing_val}");
    assert_eq!(missing_val["checks"][0]["level"], "fail");
    assert!(missing_val["checks"][0]["fix"].is_string());
    assert_eq!(missing_val["checks"][1]["level"], "ok");
    assert_eq!(missing_val["checks"][2]["level"], "ok");

    let direct_missing_text = assert_output(
        repo.command()
            .env("PATH", empty_path.path())
            .args(["health"])
            .output()
            .unwrap(),
        1,
        &["FAIL git:", "; fix: ", "ok   one-area:", "ok   schemas:"],
    );
    let grouped_missing_text = assert_output(
        repo.command()
            .env("PATH", empty_path.path())
            .args(["checks", "health"])
            .output()
            .unwrap(),
        1,
        &["FAIL git:", "; fix: ", "ok   one-area:", "ok   schemas:"],
    );
    assert_eq!(grouped_missing_text, direct_missing_text);

    // Both bare `health` and grouped `checks health` reject extra args and `--request` with Usage.
    for args in [
        &["health", "extra"][..],
        &["checks", "health", "extra"][..],
        &["health", "--root", "."][..],
        &["checks", "health", "--root", "."][..],
    ] {
        let out = repo.command().args(args).output().unwrap();
        let (stdout, _) = assert_output(out, 2, &["usage: hgl-ai checks health"]);
        assert!(stdout.is_empty(), "{args:?}: {stdout}");
    }

    let run_stdin = |args: &[&str], body: &str| {
        let mut child = repo
            .command()
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let _ = child.stdin.take().unwrap().write_all(body.as_bytes());
        child.wait_with_output().unwrap()
    };
    for (args, stdin) in [
        (&["health", "--request", "-"][..], "{}"),
        (&["health", "--request", "-"], "{"),
        (&["checks", "health", "--request", "-"], "{}"),
        (&["checks", "health", "--request", "-"], "{"),
        (&["health", "--request", "missing.json"], ""),
        (&["checks", "health", "--request", "missing.json"], ""),
        (&["--request", "missing.json", "health"], ""),
    ] {
        let out = run_stdin(args, stdin);
        let (stdout, _) = assert_output(out, 2, &["takes no --request"]);
        assert!(stdout.is_empty(), "{args:?}: {stdout}");
    }
}

#[test]
fn a_batch_member_may_update_only_its_own_entry_in_a_providers_lib_toml() {
    let repo = repo();
    repo.git(&["checkout", "-q", "main"]);
    let before =
        "name = \"recipe\"\njob = \"Shared recipe.\"\nplatforms = [\"linux-x86_64\"]\nusers = []\n";
    let after = "name = \"recipe\"\njob = \"Shared recipe.\"\nplatforms = [\"linux-x86_64\"]\nusers = [\"tree\"]\n";
    repo.write("libs/recipe/lib.toml", before);
    repo.commit();
    repo.pull_request(
        21,
        "main",
        &[
            ("units/tree/src/lib.rs", "b\n"),
            ("libs/recipe/lib.toml", after),
        ],
    );
    repo.pull_request(22, "main", &[("units/cap/src/lib.rs", "b\n")]);
    repo.git(&["checkout", "-q", "-B", "change", "main"]);
    repo.merge_member(21);
    repo.merge_member(22);
    assert_output(
        repo.check("change", &["--base", "main"]),
        0,
        &["change: pass"],
    );

    // Adding another user's name in a batch member is refused.
    let bad = "name = \"recipe\"\njob = \"Shared recipe.\"\nplatforms = [\"linux-x86_64\"]\nusers = [\"cap\"]\n";
    repo.pull_request(
        23,
        "main",
        &[
            ("units/tree/src/lib.rs", "c\n"),
            ("libs/recipe/lib.toml", bad),
        ],
    );
    repo.git(&["checkout", "-q", "-B", "change", "main"]);
    repo.merge_member(23);
    assert_output(repo.check("change", &["--base", "main"]), 3, &["one-area"]);

    // Changing the executable bit on provider lib.toml is refused for ordinary changes and batches.
    repo.git(&["checkout", "-q", "-B", "change", "main"]);
    repo.write("units/tree/src/lib.rs", "d\n");
    let lib_file = repo.write("libs/recipe/lib.toml", after);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&lib_file, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let _ = lib_file;
    repo.stage();
    repo.git(&["update-index", "--chmod=+x", "libs/recipe/lib.toml"]);
    repo.git(&["commit", "-qm", "chmod"]);
    assert_output(repo.check("change", &["--base", "main"]), 3, &["one-area"]);

    let chmod_head = repo.rev("HEAD");
    repo.git(&["checkout", "-q", "-B", "change", "main"]);
    repo.git(&[
        "merge",
        "--no-ff",
        "-qm",
        &format!("Batch: merge #24 at {chmod_head}"),
        &chmod_head,
    ]);
    assert_output(repo.check("change", &["--base", "main"]), 3, &["one-area"]);
}
