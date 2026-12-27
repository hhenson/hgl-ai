#[test]
fn installed_program_reads_a_unit_recipe() {
    let exe = std::path::Path::new("bin/hgl-ai-builder");
    let exe = if exe.is_file() {
        exe
    } else {
        std::path::Path::new(env!("CARGO_BIN_EXE_hgl-ai-builder"))
    };
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("recipe.toml");
    std::fs::write(&file, include_str!("../recipe.toml")).unwrap();
    let out = std::process::Command::new(exe)
        .args(["build", "recipe"])
        .arg(file)
        .arg("--json")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let recipe: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(recipe["unit"], "builder");
    assert_eq!(recipe["step"][2]["name"], "compile");
}
