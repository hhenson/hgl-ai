//! The contract tests of the unit, from its `unit.toml` (kit `testing::contract`): each
//! `ok` example of `cmd.checks.*.v1` is run and checked, each `bad` one must fail.

use std::{fs, path::PathBuf};

use hgl_ai_kit::testing::{contract, schema::Schemas};
use serde_json::json;

/// What the player reads, written out from the test program: `contracts/common`,
/// `contracts/checks` (embedded by `build.rs`) and `unit.toml`. A tester has no checkout.
struct Data(tempfile::TempDir);

const FILES: &[(&str, &[u8])] = include!(concat!(env!("OUT_DIR"), "/examples.rs"));

impl Data {
    fn new() -> Self {
        let data = Self(tempfile::tempdir().unwrap());
        assert!(!FILES.is_empty(), "no contracts embedded");
        for (name, bytes) in FILES {
            let path = data.contracts().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }
        fs::write(data.unit_toml(), include_bytes!("../unit.toml")).unwrap();
        data
    }

    fn contracts(&self) -> PathBuf {
        self.0.path().join("contracts")
    }

    fn roots(&self) -> Vec<PathBuf> {
        vec![
            self.contracts().join("common"),
            self.contracts().join("checks"),
        ]
    }

    fn unit_toml(&self) -> PathBuf {
        self.0.path().join("unit.toml")
    }
}

#[test]
fn the_commands_play_their_examples() {
    let data = Data::new();
    let report = contract::command(&data.roots(), &data.unit_toml(), &hgl_ai_checks::Checks);
    report.assert_clean();
    assert!(
        FILES
            .iter()
            .all(|(name, _)| !name.starts_with("common/alive.v1.examples/"))
    );
    let manifest: toml::Value = toml::from_str(include_str!("../unit.toml")).unwrap();
    for name in manifest["provides"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(toml::Value::as_str)
    {
        for kind in ["ok", "bad"] {
            let prefix = format!("checks/{name}.examples/{kind}/");
            let mut files = FILES
                .iter()
                .map(|(path, _)| *path)
                .filter(|path| path.starts_with(&prefix))
                .peekable();
            assert!(files.peek().is_some(), "{name} has no {kind} examples");
            for path in files {
                let path = data.contracts().join(path);
                assert!(
                    report.played.contains(&path.display().to_string()),
                    "{} was not played",
                    path.display()
                );
            }
        }
    }
}

/// An argument is any text: `--root` takes an absolute path, `.` or `../repo`.
#[test]
fn the_arguments_may_be_any_path() {
    let mut schemas = Schemas::built();
    for command in ["change", "contracts", "units", "literals", "layers"] {
        let file = PathBuf::from(format!(
            "contracts/checks/cmd.checks.{command}.v1.schema.json"
        ));
        for root in ["/srv/checkout", ".", "../repo", "~/work/repo", "a b"] {
            let run = json!({"args": [command, "--root", root], "exit": 0});
            let found = schemas.validate(&file, &run);
            assert!(found.is_empty(), "{command} {root}: {found:?}");
        }
        let empty = json!({"args": [command, ""], "exit": 0});
        assert!(
            !schemas.validate(&file, &empty).is_empty(),
            "{command}: an empty argument"
        );
    }
}

/// The release tests run every test target of `Cargo.toml` once, by Cargo's name for it,
/// which the pack keeps, with no unstable libtest option: stable libtest refuses
/// `--format=json`.
#[test]
fn release_tests_run_every_test_target() {
    let recipe: serde_json::Value = toml::from_str(include_str!("../tests.toml")).unwrap();
    let expected = [
        ("unit", "tests/hgl_ai_checks", &[][..]),
        ("contracts", "tests/contracts", &["step:unit"]),
        (
            "git_change",
            "tests/git_change",
            &["tool:git", "step:contracts"],
        ),
        (
            "git_contracts",
            "tests/git_contracts",
            &["tool:git", "step:contracts"],
        ),
        (
            "git_units",
            "tests/git_units",
            &["tool:git", "step:contracts"],
        ),
        (
            "git_literals",
            "tests/git_literals",
            &["tool:git", "step:contracts"],
        ),
        (
            "git_layers",
            "tests/git_layers",
            &["tool:git", "step:contracts"],
        ),
        ("gate", "tests/gate", &["tool:git", "step:contracts"]),
    ];
    let steps = recipe["step"].as_array().unwrap();
    assert_eq!(steps.len(), expected.len(), "{steps:?}");
    for (step, (name, run, needs)) in steps.iter().zip(expected) {
        assert_eq!(step["name"], name);
        assert_eq!(step["run"], run, "{name}");
        assert_eq!(step["parser"], "cargo", "{name}");
        let found = step["needs"].as_array().cloned().unwrap_or_default();
        assert_eq!(found, needs, "{name}");
    }
    // Each `[[test]]` of the manifest, and the library's own cases, are a step; and
    // each source Cargo would find in `tests/` by itself is a `[[test]]` (`build.rs`).
    let manifest: toml::Value = toml::from_str(include_str!("../Cargo.toml")).unwrap();
    let mut paths: Vec<&str> = manifest["test"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["path"].as_str().unwrap())
        .collect();
    paths.sort();
    let found: &[&str] = include!(concat!(env!("OUT_DIR"), "/test_sources.rs"));
    assert_eq!(
        paths, found,
        "a test source is not a [[test]] of Cargo.toml"
    );
    let mut targets: Vec<String> = manifest["test"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| format!("tests/{}", t["name"].as_str().unwrap()))
        .collect();
    targets.push(format!(
        "tests/{}",
        manifest["lib"]["name"].as_str().unwrap()
    ));
    targets.sort();
    let mut runs: Vec<String> = expected.iter().map(|(_, run, _)| run.to_string()).collect();
    runs.sort();
    assert_eq!(runs, targets);
}
