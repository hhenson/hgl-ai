use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

pub struct Fixture(tempfile::TempDir);

impl Fixture {
    pub fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    pub fn root(&self) -> &Path {
        self.0.path()
    }

    pub fn write(&self, path: &str, text: &str) -> PathBuf {
        let file = self.root().join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, text).unwrap();
        file
    }

    pub fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_hgl-ai-ci"));
        cmd.current_dir(self.root())
            .env_remove("HGL_AI_STRUCTURE_BASE");
        cmd
    }

    #[allow(dead_code)] // The workspace runner starts in the current directory.
    pub fn check(&self, subcommand: &str, args: &[&str]) -> Output {
        self.command()
            .args([subcommand, "--root"])
            .arg(self.root())
            .args(args)
            .output()
            .unwrap()
    }
}

pub fn assert_output(output: Output, code: i32, fragments: &[&str]) -> (String, String) {
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(code), "{stdout}\n{stderr}");
    for fragment in fragments {
        assert!(
            stdout.contains(fragment) || stderr.contains(fragment),
            "{fragment:?} missing:\n{stdout}\n{stderr}"
        );
    }
    (stdout, stderr)
}
