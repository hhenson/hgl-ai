#[cfg(unix)]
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

#[cfg(all(windows, target_arch = "x86_64", target_env = "msvc"))]
#[test]
fn build_one_compiles_offline_and_returns_the_compiler_failure() {
    use std::{fs, process::Command};
    let dir = tempfile::tempdir().unwrap();
    for (name, source, code) in [
        ("working tree", "fn main() {}", 0),
        (
            "broken tree",
            r#"compile_error!("broken fixture"); fn main() {}"#,
            101,
        ),
    ] {
        let tree = dir.path().join(name);
        let project = tree.join("tiny crate");
        fs::create_dir_all(project.join("src")).unwrap();
        fs::write(project.join("src/main.rs"), source).unwrap();
        fs::write(
            project.join("Cargo.toml"),
            "[package]\nname = 'tiny'\nversion = '0.1.0'\nedition = '2021'\n[workspace]\n",
        )
        .unwrap();
        fs::write(
            tree.join("recipe.toml"),
            r#"
repo = "tiny"
env = { RECIPE_VAR = "one & two", STEP_VAR = "old" }
[[step]]
name = "skip"
run = "exit 40"
[[step]]
name = "compile"
arch = ["x86_64"]
cwd = "tiny crate"
env = { STEP_VAR = "$RECIPE_VAR's value" }
run.default = "exit 41"
run.windows = '''
if ($env:RECIPE_VAR -cne 'one & two' -or $env:STEP_VAR -cne "one & two's value") { exit 42 }
cargo build --offline --target x86_64-pc-windows-msvc --target-dir out
Write-Output 'finished'
'''
"#,
        )
        .unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_hgl-ai-builder"))
            .arg("build-one")
            .arg(&tree)
            .arg("compile")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(code), "{out:?}");
        let exe = project.join("out/x86_64-pc-windows-msvc/debug/tiny.exe");
        if code == 0 {
            assert!(fs::read(exe).unwrap().starts_with(b"MZ"));
        } else {
            assert!(!exe.exists());
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("broken fixture"),
                "{out:?}"
            );
        }
    }
}
