//! Keep unattended CLI launches behind the shared authentication and stdio policy.
use std::path::Path;

use regex::Regex;

#[test]
fn unattended_cli_spawn_sites_use_the_launcher() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let direct = Regex::new(r#"Command\s*::\s*new\s*\(\s*(?:"(?:[^"]*/)?(?:agy|claude|codex|gh)"|(?:&?\w+\.)?runtime\.(?:as_str|to_string)\()"#).unwrap();
    let mut dirs: Vec<_> = crates
        .read_dir()
        .unwrap()
        .map(|e| e.unwrap().path().join("src"))
        .collect();
    while let Some(dir) = dirs.pop() {
        for item in dir.read_dir().unwrap() {
            let path = item.unwrap().path();
            if path.is_dir() {
                if path.file_name().unwrap() != "tests" {
                    dirs.push(path);
                }
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                let source = std::fs::read_to_string(&path).unwrap();
                assert!(
                    !direct.is_match(&source),
                    "direct CLI launch in {}",
                    path.display()
                );
            }
        }
    }

    // Runtime paths can be configured, so literal executable names alone are
    // insufficient. Check each dispatch boundary as well.
    for (file, required, bypass) in [
        (
            "install/src/doctor/codex.rs",
            "Cmd::unattended(",
            "Cmd::new(",
        ),
        ("install/src/doctor.rs", "Cmd::unattended(gh", "Cmd::new(gh"),
        ("bridge/src/turn.rs", "proc::run_agent(", "proc::run("),
        (
            "bridge/src/screen/runtime.rs",
            "proc::run_agent(",
            "proc::run(",
        ),
        (
            "hgl-ai/src/cmd/precheck/judgement.rs",
            "proc::run_agent(",
            "proc::run(",
        ),
        (
            "bridge/src/proc.rs",
            "unattended::auth_probe(",
            "Command::new(&spec.program)",
        ),
        (
            "usage/src/lib.rs",
            "unattended::command(",
            "Command::new(prog)",
        ),
        (
            "gh/src/exec.rs",
            "unattended::command(",
            "Command::new(&self.program)",
        ),
        (
            "gh/src/exec/controller_merge.rs",
            "unattended::command(",
            "Command::new(&gh.program)",
        ),
        (
            "hgl-ai/src/cmd/tree.rs",
            "super::gh::configured_gh(",
            "Command::new(",
        ),
    ] {
        let source = std::fs::read_to_string(crates.join(file)).unwrap();
        assert!(
            source.contains(required) && !source.contains(bypass),
            "unguarded dispatch in {file}"
        );
    }
}
