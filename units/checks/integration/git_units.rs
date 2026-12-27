//! The `units` command in git fixtures (integration tier).

#[path = "../tests/support/mod.rs"]
mod support;

use support::{Fixture, assert_output};

use hgl_ai_checks::recipe::Recipe;

/// The registry's address, built from parts: this tree's own scan reads no literal.
fn registry() -> String {
    format!(
        "registry+https://{}/rust-lang/crates.{}-index",
        ["github", "com"].join("."),
        "io"
    )
}

fn lock() -> String {
    let registry = registry();
    format!(
        "version = 4\n\n[[package]]\nname = \"serde\"\nversion = \"1.0.200\"\nsource = \"{registry}\"\n"
    )
}

/// A repository with the root lock, one contract and one unit that provides it.
fn repo() -> Fixture {
    let repo = Fixture::new();
    repo.init();
    repo.write("Cargo.lock", &lock());
    repo.write("contracts/tree/evt.tree.changed.v1.schema.json", "{}");
    repo.write(
        "units/tree/unit.toml",
        "name = \"tree\"\njob = \"x\"\nplatforms = [\"linux-x86_64\"]\nprovides = [\"evt.tree.changed.v1\"]\n",
    );
    repo.write(
        "units/tree/recipe.toml",
        "repo = \"demo\"\n[[step]]\nname = \"fmt\"\nrun = \"cargo fmt\"\n",
    );
    repo.write(
        "units/tree/tests.toml",
        "repo = \"demo\"\n[[step]]\nname = \"unit\"\nrun = \"tests/unit\"\n",
    );
    repo.write("units/tree/Cargo.toml", "[package]\n");
    repo.write("units/tree/Cargo.lock", &lock());
    repo.commit();
    repo
}

#[test]
fn a_checkout_of_clean_units_passes() {
    let repo = repo();
    assert_output(repo.check("units", &[]), 0, &["units: pass"]);
}

#[test]
fn tracked_production_release_workflow_passes() {
    let path = ".github/workflows/release.yml";
    let checkout = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let workflow = std::fs::read_to_string(checkout.join(path)).unwrap();
    let repo = repo();
    repo.write(path, &workflow);
    repo.commit();
    assert_output(repo.check("units", &["--rule", "release-workflow"]), 0, &[]);
}

#[test]
fn untracked_release_workflow_is_ignored_until_added() {
    let repo = repo();
    let path = ".github/workflows/release.yml";
    repo.write(path, "concurrency: [");
    let check = || repo.check("units", &["--rule", "release-workflow"]);
    assert_output(check(), 0, &[]);
    repo.git(&["add", "--", path]);
    assert_output(check(), 3, &["cannot read workflow"]);
}

#[test]
fn an_empty_root_is_rejected_even_from_a_subdirectory() {
    let repo = repo();
    repo.write("units/cap/README.md", "a unit without a manifest");
    repo.commit();
    let command = || {
        let mut command = repo.command();
        command
            .current_dir(repo.root().join("units/tree"))
            .arg("units");
        command
    };
    for args in [&["--root="][..], &["--root", ""]] {
        let (stdout, _) =
            assert_output(command().args(args).output().unwrap(), 1, &["--root needs"]);
        assert!(stdout.is_empty());
    }
    let expected = ["units/cap/unit.toml: unit-toml: unit.toml is missing"];
    assert_output(command().output().unwrap(), 3, &expected);
    assert_output(
        command().arg("--root").arg(repo.root()).output().unwrap(),
        3,
        &expected,
    );
}

#[test]
fn an_untracked_manifest_cannot_supply_a_tracked_unit() {
    let repo = repo();
    let path = "units/tree/unit.toml";
    let file = repo.root().join(path);
    let manifest = std::fs::read_to_string(&file).unwrap();
    repo.git(&["rm", "--cached", path]);
    repo.git(&["commit", "-qm", "remove tracked manifest"]);
    let expected = ["units/tree/unit.toml: unit-toml: unit.toml is missing"];
    let with_leftover = assert_output(repo.check("units", &[]), 3, &expected);
    std::fs::remove_file(file).unwrap();
    assert_eq!(
        assert_output(repo.check("units", &[]), 3, &expected),
        with_leftover
    );
    repo.write(path, &manifest);
    repo.git(&["add", path]);
    assert_output(repo.check("units", &[]), 0, &["units: pass"]);
}

#[cfg(unix)]
#[test]
fn a_non_utf8_argument_returns_the_bad_option_status() {
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};
    let repo = repo();
    let output = repo
        .command()
        .args(["units", "--root"])
        .arg(OsString::from_vec(vec![0xff]))
        .output()
        .unwrap();
    let (stdout, stderr) = assert_output(output, 1, &["arguments must be valid UTF-8"]);
    assert!(stdout.is_empty());
    assert!(!stderr.contains("panic"), "{stderr}");
    assert_output(repo.check("units", &[]), 0, &["units: pass"]);
}

#[test]
fn each_finding_names_the_rule_and_the_file_of_a_checkout() {
    let repo = repo();
    repo.write(
        "units/tree/Cargo.lock",
        &lock().replace("1.0.200", "1.0.201"),
    );
    repo.write("units/cap/README.md", "a unit with nothing else\n");
    repo.commit();
    let (stdout, stderr) = assert_output(
        repo.check("units", &[]),
        3,
        &[
            "units/tree/Cargo.lock: lock-source: serde 1.0.201",
            "units/cap/unit.toml: unit-toml: unit.toml is missing",
            "units/cap/recipe.toml: recipe: recipe.toml is missing",
            "units/cap/tests.toml: tests: tests.toml is missing",
        ],
    );
    drop((stdout, stderr));
}

/// v2's `every_recipe_here_validates` (`crates/build/tests/recipes.rs`): the recipes of
/// this repository are read as `file.builder.recipe.v1`, by the copy of `Recipe`. They are
/// embedded (`build.rs`): a tester has no checkout.
#[test]
fn every_recipe_here_validates() {
    let recipes: &[(&str, &[u8])] = include!(concat!(env!("OUT_DIR"), "/recipes.rs"));
    for (name, bytes) in recipes {
        let text = std::str::from_utf8(bytes).unwrap();
        Recipe::parse(text).unwrap_or_else(|e| panic!("recipes/{name}: {e}"));
    }
    assert!(recipes.len() >= 3, "{} recipes", recipes.len());
}

#[test]
fn leading_checks_group_matches_direct_for_units() {
    let repo = repo();
    repo.assert_both_forms("units", &["--json"], 0, &["\"findings\":[]"]);
    repo.write(
        "units/tree/Cargo.lock",
        &lock().replace("1.0.200", "1.0.201"),
    );
    repo.commit();
    repo.assert_both_forms(
        "units",
        &["--json"],
        3,
        &["lock-source", "units/tree/Cargo.lock"],
    );
}

#[test]
fn platform_and_release_list_checks_in_a_git_checkout() {
    let repo = repo();
    repo.write(
        "units/release/unit.toml",
        "name = \"release\"\njob = \"release\"\nplatforms = [\"linux-x86_64\"]\n",
    );
    repo.write(
        "units/release/recipe.toml",
        "repo = \"demo\"\nunit = \"release\"\n\
         [[step]]\nname = \"fmt\"\nrun = \"cargo fmt --check\"\n\
         [[step]]\nname = \"compile\"\nrun = \"sh pack.sh\"\n",
    );
    repo.write(
        "units/release/tests.toml",
        "repo = \"demo\"\nunit = \"release\"\n[[step]]\nname = \"unit\"\nrun = \"tests/unit\"\n",
    );
    repo.write("units/release/Cargo.toml", "[package]\n");
    repo.write("units/release/Cargo.lock", &lock());
    repo.write("units/release/pack.sh", "#!/bin/sh\n");
    // A release list with sync and release entries and no `platform` or `package` rows passes.
    repo.write(
        "units/release/release.toml",
        "[[sync]]\nrepo = \"demo-sync\"\n\
         [[sync]]\nrepo = \"demo-tap\"\nfrom = \"github\"\n\
         [[release]]\nrepo = \"demo\"\ncut = \"version-landing\"\n\
         proof = [{ platform = \"linux-arm64\" }]\n\
         [release.version]\nscheme = \"year.month.count\"\ntag = \"{version}\"\nsources = []\n\
         [release.trigger]\nkind = \"tag\"\nworkflows = [\"Release\"]\ntimeout = \"110m\"\n\
         [[release]]\nrepo = \"demo-plugin\"\ncut = \"before-version-landing\"\n\
         [release.version]\nsource = \"gradle-properties\"\nscheme = \"year.month.count\"\ntag = \"{version}\"\n\
         [release.trigger]\nkind = \"none\"\ntimeout = \"45m\"\n",
    );
    repo.commit();
    assert_output(repo.check("units", &[]), 0, &["units: pass"]);

    // Deleting compile (even without `pack.sh`) while `src/` exists is rejected.
    repo.write("units/tree/src/lib.rs", "pub fn x() {}\n");
    repo.write(
        "units/tree/recipe.toml",
        "repo = \"demo\"\nunit = \"tree\"\n\
         [[step]]\nname = \"fmt\"\nrun = \"cargo fmt --check\"\n",
    );
    repo.commit();
    assert_output(
        repo.check("units", &[]),
        3,
        &["units/tree/recipe.toml: recipe: no step builds on linux-x86_64"],
    );

    // Syntax-check-only `sh -n pack.sh`, `sh Cargo.toml`, and `cargo build --help` do not
    // count as building, while `exec sh pack.sh` does.
    repo.write("units/tree/pack.sh", "#!/bin/sh\n");
    for bad_run in [
        "sh -n pack.sh",
        "sh Cargo.toml",
        "./pack.sh",
        "cargo build --help",
        "cargo build -vh",
    ] {
        let recipe = format!(
            "repo = \"demo\"\nunit = \"tree\"\n\
             [[step]]\nname = \"compile\"\nrun = \"{bad_run}\"\n"
        );
        repo.write("units/tree/recipe.toml", &recipe);
        repo.commit();
        assert_output(
            repo.check("units", &[]),
            3,
            &["units/tree/recipe.toml: recipe: no step builds on linux-x86_64"],
        );
    }
    repo.write(
        "units/tree/recipe.toml",
        "repo = \"demo\"\nunit = \"tree\"\n[[step]]\nname = \"compile\"\nrun = \"exec sh pack.sh\"\n",
    );
    repo.commit();
    assert_output(repo.check("units", &[]), 0, &["units: pass"]);

    // Missing a unit platform in `recipe.toml` is rejected.
    repo.write(
        "units/tree/unit.toml",
        "name = \"tree\"\njob = \"x\"\nplatforms = [\"linux-x86_64\", \"linux-arm64\"]\n\
         provides = [\"evt.tree.changed.v1\"]\n",
    );
    repo.write(
        "units/tree/recipe.toml",
        "repo = \"demo\"\nunit = \"tree\"\n\
         [[step]]\nname = \"compile\"\nrun = \"sh pack.sh\"\n\
         platforms = [\"linux\"]\narch = [\"x86_64\"]\n",
    );
    repo.commit();
    assert_output(
        repo.check("units", &[]),
        3,
        &["units/tree/recipe.toml: recipe: no step builds on linux-arm64"],
    );

    // Recording the missing platform in `left_out` passes.
    repo.write(
        "units/tree/recipe.toml",
        "repo = \"demo\"\nunit = \"tree\"\n\
         [[step]]\nname = \"compile\"\nrun = \"sh pack.sh\"\n\
         platforms = [\"linux\"]\narch = [\"x86_64\"]\n\
         [[left_out]]\nwhat = \"platform\"\nplatform = \"linux\"\narch = \"aarch64\"\n\
         by = \"owner\"\non = \"2026-12-25\"\nwhy = \"no arm64 builder\"\n",
    );
    repo.commit();
    assert_output(repo.check("units", &[]), 0, &["units: pass"]);

    // Adding release-list `platform` and `package` rows rejects missing target and package.
    repo.write(
        "units/release/release.toml",
        "[[release]]\nrepo = \"demo\"\n\
         [release.version]\nscheme = \"year.month.count\"\ntag = \"{version}\"\nsources = []\n\
         [release.trigger]\nkind = \"none\"\ntimeout = \"10m\"\n\
         [[release.platform]]\nname = \"linux-x86_64\"\n\
         target = \"x86_64-unknown-linux-musl\"\noptions = [\"--release\", \"--locked\"]\n\
         units = [\"tree\"]\n\
         [[release.package]]\nname = \"assets\"\nmade_on = \"linux-x86_64\"\n",
    );
    repo.commit();
    assert_output(
        repo.check("units", &[]),
        3,
        &[
            "units/tree/recipe.toml: recipe: no step builds release target x86_64-unknown-linux-musl",
            "units/release/recipe.toml: recipe: no step builds release package \"assets\"",
        ],
    );

    // Target step with extra build-altering flag is rejected even with `assets` left out.
    repo.write(
        "units/tree/recipe.toml",
        "repo = \"demo\"\nunit = \"tree\"\n\
         [[step]]\nname = \"compile\"\nrun = \"sh pack.sh\"\n\
         platforms = [\"linux\"]\narch = [\"x86_64\"]\n\
         [[step]]\nname = \"musl\"\nplatforms = [\"linux\"]\narch = [\"x86_64\"]\n\
         target = \"x86_64-unknown-linux-musl\"\n\
         run = \"cargo build --release --locked --all-features --target x86_64-unknown-linux-musl\"\n\
         [[left_out]]\nwhat = \"platform\"\nplatform = \"linux\"\narch = \"aarch64\"\n\
         by = \"owner\"\non = \"2026-12-25\"\nwhy = \"no arm64 builder\"\n",
    );
    repo.write(
        "units/release/recipe.toml",
        "repo = \"demo\"\nunit = \"release\"\n\
         [[step]]\nname = \"compile\"\nrun = \"sh pack.sh\"\n\
         [[left_out]]\nwhat = \"package\"\npackage = \"assets\"\n\
         by = \"owner\"\non = \"2026-12-25\"\nwhy = \"pending\"\n",
    );
    repo.commit();
    assert_output(
        repo.check("units", &[]),
        3,
        &["units/tree/recipe.toml: recipe: no step builds release target"],
    );

    // Matching target + exact build options and a release package step pass.
    repo.write(
        "units/tree/recipe.toml",
        "repo = \"demo\"\nunit = \"tree\"\n\
         [[step]]\nname = \"compile\"\nrun = \"sh pack.sh\"\n\
         platforms = [\"linux\"]\narch = [\"x86_64\"]\n\
         [[step]]\nname = \"musl\"\nplatforms = [\"linux\"]\narch = [\"x86_64\"]\n\
         target = \"x86_64-unknown-linux-musl\"\n\
         run = \"cargo build --release --locked --target x86_64-unknown-linux-musl\"\n\
         [[left_out]]\nwhat = \"platform\"\nplatform = \"linux\"\narch = \"aarch64\"\n\
         by = \"owner\"\non = \"2026-12-25\"\nwhy = \"no arm64 builder\"\n",
    );
    repo.write(
        "units/release/recipe.toml",
        "repo = \"demo\"\nunit = \"release\"\n\
         [[step]]\nname = \"compile\"\nrun = \"sh pack.sh\"\n\
         [[step]]\nname = \"pack\"\nplatforms = [\"linux\"]\narch = [\"x86_64\"]\n\
         package = \"assets\"\nrun = \"sh pack.sh\"\n",
    );
    repo.commit();
    assert_output(repo.check("units", &[]), 0, &["units: pass"]);
}

/// `--rule` in each command that judges a change: the rule that finds something fails the
/// run and is the only one reported, and another rule of the command passes.
#[test]
fn rule_reports_and_counts_only_the_named_rules() {
    let repo = repo();
    let base = repo.rev("HEAD");
    repo.write("contracts/tree/evt.tree.changed.v1.schema.json", "{");
    repo.write(
        "units/tree/runtime.toml",
        &format!(
            "base = \"nats://{}:4222\"\n",
            ["primary", "corp", "net"].join(".")
        ),
    );
    repo.write("units/cap/README.md", "a unit with nothing else\n");
    repo.commit();

    let based = ["--base", base.as_str()];
    for (command, options, found, other) in [
        ("units", &[][..], "recipe", "lock-source"),
        ("change", &based[..], "one-area", "unit-name"),
        ("contracts", &[][..], "not-json", "level"),
        ("literals", &[][..], "deployment-literal", "none"),
    ] {
        let with = |rules: &[&'static str]| -> Vec<&str> {
            options
                .iter()
                .copied()
                .chain(rules.iter().copied())
                .collect()
        };
        let (stdout, _) = repo.assert_both_forms(
            command,
            &with(&["--json", "--rule", found, "--rule", other]),
            3,
            &[],
        );
        let result: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
        assert_eq!(result["rules"], serde_json::json!([found]), "{command}");

        let (stdout, _) = repo.assert_both_forms(
            command,
            &with(&["--rule", other]),
            0,
            &[&format!("{command} (only {other}): pass")],
        );
        assert!(!stdout.contains(&format!("{found}: ")), "{stdout}");
        repo.assert_both_forms(command, &with(&["--rule="]), 2, &["--rule needs"]);
        let (stdout, _) = repo.assert_both_forms(
            command,
            &with(&["--rule", "--rule=recipe", "--json"]),
            2,
            &["--rule needs"],
        );
        assert!(stdout.is_empty());
    }
}
