use std::path::Path;

#[test]
fn command_examples() {
    let unit = Path::new(env!("CARGO_MANIFEST_DIR"));
    let report = hgl_ai_kit::testing::contract::command(
        &[unit.join("../../contracts")],
        &unit.join("unit.toml"),
        &hgl_ai_roles::Roles::default(),
    );
    report.assert_clean();
    assert!(report.played.iter().any(|s| s.ends_with("/assign.json")));
    assert!(
        report
            .played
            .iter()
            .any(|s| s.contains("cmd.roles.note-send.v1.examples/ok/"))
    );
    // The live control exchange is checked with the built program.
    assert!(
        report
            .not_run
            .iter()
            .any(|s| s.ends_with("/controller-ended.json"))
    );
}
