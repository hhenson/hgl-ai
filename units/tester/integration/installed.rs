/// The real program, without the relay of the turn that these tests may run in.
fn installed() -> std::process::Command {
    let exe = std::path::Path::new("bin/hgl-ai-tester");
    let exe = if exe.is_file() {
        exe
    } else {
        std::path::Path::new(env!("CARGO_BIN_EXE_hgl-ai-tester"))
    };
    let mut program = std::process::Command::new(exe);
    program
        .env_remove("HGL_AI_RELAY")
        .env_remove("HGL_AI_NOTE_TOKEN");
    program
}

#[test]
fn installed_program_helps_without_a_host_file_or_a_relay() {
    let dir = tempfile::tempdir().unwrap();
    for flag in ["--help", "-h"] {
        let out = installed()
            .args(["test", flag])
            .env("HGL_AI_HOST_FILE", dir.path().join("missing.toml"))
            .env("HGL_AI_RELAY", "nothing")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(text.contains("log RUN [--step STEP]"), "{text}");
    }
}

#[test]
fn installed_program_reads_a_unit_recipe() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("tests.toml");
    std::fs::write(&file, include_str!("../tests.toml")).unwrap();
    let out = installed()
        .args(["test", "recipe"])
        .arg(file)
        .arg("--json")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let recipe: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(recipe["unit"], "tester");
    assert_eq!(recipe["step"][2]["name"], "parsers");
}
