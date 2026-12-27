//! Fixture repositories for the integration tier: a real git repository in a directory of
//! its own, and the unit's program run in it. v2's `crates/ci/tests/support`, moved.

#![allow(dead_code)] // Each test target uses some of it.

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

    pub fn with_spaces() -> Self {
        Self(
            tempfile::Builder::new()
                .prefix("checks fixture ")
                .tempdir()
                .unwrap(),
        )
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

    /// The unit's program, run in the fixture.
    pub fn command(&self) -> Command {
        let mut cmd = Command::new(binary());
        cmd.current_dir(self.root());
        cmd
    }

    /// `hgl-ai-checks SUBCOMMAND --root ROOT ARGS...`.
    pub fn check(&self, subcommand: &str, args: &[&str]) -> Output {
        self.command()
            .args([subcommand, "--root"])
            .arg(self.root())
            .args(args)
            .output()
            .unwrap()
    }

    /// `hgl-ai-checks checks SUBCOMMAND --root ROOT ARGS...`.
    pub fn check_grouped(&self, subcommand: &str, args: &[&str]) -> Output {
        self.command()
            .args(["checks", subcommand, "--root"])
            .arg(self.root())
            .args(args)
            .output()
            .unwrap()
    }

    /// Run both direct and `checks`-grouped forms and assert identical output and exit status.
    pub fn assert_both_forms(
        &self,
        subcommand: &str,
        args: &[&str],
        code: i32,
        fragments: &[&str],
    ) -> (String, String) {
        let direct = assert_output(self.check(subcommand, args), code, fragments);
        let grouped = assert_output(self.check_grouped(subcommand, args), code, fragments);
        assert_eq!(grouped, direct, "{subcommand} {args:?}: grouped != direct");
        direct
    }

    pub fn git(&self, args: &[&str]) {
        assert_output(
            Command::new("git")
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .current_dir(self.root())
                .env("GIT_AUTHOR_NAME", "fixture")
                .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
                .env("GIT_COMMITTER_NAME", "fixture")
                .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
                .output()
                .unwrap(),
            0,
            &[],
        );
    }

    pub fn rev(&self, name: &str) -> String {
        let out = Command::new("git")
            .args(["rev-parse", "--verify", name])
            .current_dir(self.root())
            .output()
            .unwrap();
        let (stdout, _) = assert_output(out, 0, &[]);
        stdout.trim().to_owned()
    }

    /// The branch `pr-N` from `from`: a pull request that writes `files`. The branch that
    /// was checked out is again. Its head.
    pub fn pull_request(&self, pr: u64, from: &str, files: &[(&str, &str)]) -> String {
        let branch = format!("pr-{pr}");
        self.git(&["checkout", "-q", "-b", &branch, from]);
        for (path, text) in files {
            self.write(path, text);
        }
        self.commit();
        self.git(&["checkout", "-q", "-"]);
        self.rev(&branch)
    }

    /// Merge `pr-N` as a batch does: a merge commit that names the member and its head.
    pub fn merge_member(&self, pr: u64) {
        let branch = format!("pr-{pr}");
        let subject = format!("Batch: merge #{pr} at {}", self.rev(&branch));
        self.git(&["merge", "-q", "--no-ff", "-m", &subject, &branch]);
    }

    /// Stage a submodule's pin at `path`. Nothing is checked out there.
    pub fn pin(&self, path: &str, commit: &str) {
        fs::create_dir_all(self.root().join(path)).unwrap();
        let entry = format!("160000,{commit},{path}");
        self.git(&["update-index", "--add", "--cacheinfo", &entry]);
    }

    /// Commit a submodule at `path` whose changes `.gitmodules` tells git not to show.
    pub fn ignored_submodule(&self, path: &str) {
        self.write(
            ".gitmodules",
            &format!("[submodule \"vendor\"]\n\tpath = {path}\n\turl = ./vendor\n\tignore = all\n"),
        );
        self.stage();
        self.pin(path, &self.rev("HEAD"));
        self.git(&["commit", "-qm", "submodule"]);
    }

    /// A repository in which git starts no background maintenance: that would write to
    /// `.git/objects` while a test reads it.
    pub fn init(&self) {
        self.git(&["init", "-q", "-b", "main"]);
        // Keep fixture bytes unchanged across checkouts, including Git for Windows.
        self.git(&["config", "core.autocrlf", "false"]);
        self.git(&["config", "maintenance.auto", "false"]);
        self.git(&["config", "gc.auto", "0"]);
    }

    pub fn stage(&self) {
        self.git(&["add", "-A"]);
    }

    pub fn commit(&self) {
        self.stage();
        self.git(&["commit", "-qm", "fixture", "--allow-empty"]);
    }
}

/// The unit's program: `bin/hgl-ai-checks` beside the pack's `tests/` when a tester runs
/// this program from an extracted pack, else Cargo's. A pack without it fails: it never
/// falls back to the build that made it.
pub fn binary() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().unwrap();
    if dir.ends_with("tests") {
        return dir
            .parent()
            .unwrap()
            .join("bin/hgl-ai-checks")
            .with_extension(std::env::consts::EXE_EXTENSION);
    }
    env!("CARGO_BIN_EXE_hgl-ai-checks").into()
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
