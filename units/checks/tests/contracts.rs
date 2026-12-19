//! The contract tests of the unit, from its `unit.toml` (kit `testing::contract`): each
//! `ok` example of `cmd.checks.*.v1` is run and checked, each `bad` one must fail.

use std::path::{Path, PathBuf};

use hgl_ai_kit::testing::contract;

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
