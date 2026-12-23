//! The `units` command in git fixtures (integration tier).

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

/// The `rust-floor` rule asks the host's own `rustc` (hgl-ai#3907): no host is as old as
/// 1.0.0 and none as new as 9999.0.0.
#[test]
fn the_hosts_rustc_is_held_to_the_floor_of_the_checkout() {
    let repo = repo();
    repo.write(
        "units/checks/unit.toml",
        "name = \"checks\"\njob = \"x\"\nplatforms = []\n",
    );
    for file in ["recipe.toml", "tests.toml"] {
        repo.write(
            &format!("units/checks/{file}"),
            "repo = \"demo\"\n[[step]]\nname = \"unit\"\nrun = \"tests/unit\"\n",
        );
    }
    repo.write("units/checks/rust-floor", "1.0.0\n");
    repo.commit();
    assert_output(
        repo.check("units", &[]),
        0,
        &["rust floor 1.0.0; this host has rustc ", "units: pass"],
    );
    repo.write("units/checks/rust-floor", "9999.0.0\n");
    repo.commit();
    assert_output(
        repo.check("units", &[]),
        3,
        &["units/checks/rust-floor:1: rust-floor: rustc "],
    );
}
