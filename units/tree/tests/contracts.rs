use std::path::Path;
#[test]
fn command_examples() {
    let unit = Path::new(env!("CARGO_MANIFEST_DIR"));
    let report = hgl_ai_kit::testing::contract::command(
        &[unit.join("../../contracts")],
        &unit.join("unit.toml"),
        &hgl_ai_tree::command::Tree,
    );
    report.assert_clean();
    for cmd in ["make", "copy", "list", "remove", "set-branch", "free"] {
        assert!(
            report
                .played
                .iter()
                .any(|p| p.contains(&format!("cmd.tree.{cmd}.v1.examples/ok/")))
        );
    }
}
