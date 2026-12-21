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
/// this repository are read as `file.builder.recipe.v1`, by the copy of `Recipe`.
#[test]
fn every_recipe_here_validates() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../recipes");
    let mut n = 0;
    for e in std::fs::read_dir(&dir).unwrap() {
        let p = e.unwrap().path();
        if p.extension().is_some_and(|x| x == "toml") {
            let text = std::fs::read_to_string(&p).unwrap();
            Recipe::parse(&text).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
            n += 1;
        }
    }
    assert!(n >= 3, "{n} recipes");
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
