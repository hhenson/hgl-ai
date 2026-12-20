//! The contract tests of the unit, from its `unit.toml` (kit `testing::contract`): each
//! `ok` example of `cmd.checks.*.v1` is run and checked, each `bad` one must fail.

use std::path::{Path, PathBuf};

use hgl_ai_kit::testing::{contract, schema::Schemas};
use serde_json::json;

fn contracts() -> Vec<PathBuf> {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    vec![contract::common(), manifest.join("../../contracts/checks")]
}

#[test]
fn the_commands_play_their_examples() {
    contract::command(
        &contracts(),
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("unit.toml"),
        &hgl_ai_checks::Checks,
    )
    .assert_clean();
}

/// An argument is any text: `--root` takes an absolute path, `.` or `../repo`.
#[test]
fn the_arguments_may_be_any_path() {
    let roots = contracts();
    let mut schemas = Schemas::new(&roots);
    for command in ["change", "contracts", "units", "literals"] {
        let file = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!(
            "../../contracts/checks/cmd.checks.{command}.v1.schema.json"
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
