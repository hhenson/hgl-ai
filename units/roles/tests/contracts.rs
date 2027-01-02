#[path = "support/inputs.rs"]
mod inputs;

#[test]
fn command_examples() {
    let contracts = inputs::staged(|_| true);
    let unit = tempfile::tempdir().unwrap();
    let unit = unit.path().join("unit.toml");
    std::fs::write(&unit, include_str!("../unit.toml")).unwrap();
    let report = hgl_ai_kit::testing::contract::command(
        &[contracts.path().to_owned()],
        &unit,
        &hgl_ai_roles::Roles::default(),
    );
    report.assert_clean();
    assert!(report.played.iter().any(|s| s.ends_with("/assign.json")));
    assert!(
        report
            .played
            .iter()
            .any(|s| s.ends_with("/mend-wrong-branch-ready.json"))
    );
    assert!(
        report
            .played
            .iter()
            .any(|s| s.ends_with("/mend-work-does-not-contain-branch.json"))
    );
    assert!(
        report
            .played
            .iter()
            .any(|s| s.contains("cmd.roles.note-send.v1.examples/ok/"))
    );
    assert!(
        report
            .played
            .iter()
            .any(|s| s.contains("cmd.roles.follow.v1.examples/ok/"))
    );
    assert!(
        report
            .played
            .iter()
            .any(|s| s.contains("cmd.roles.follow-check.v1.examples/ok/"))
    );
    // The live control exchange is checked with the built program.
    assert!(
        report
            .not_run
            .iter()
            .any(|s| s.ends_with("/controller-ended.json"))
    );
}
