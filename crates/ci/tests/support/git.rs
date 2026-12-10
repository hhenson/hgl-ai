use std::process::Command;

use super::{Fixture, assert_output};

impl Fixture {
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

    pub fn init(&self) {
        self.git(&["init", "-q", "-b", "main"]);
    }

    pub fn stage(&self) {
        self.git(&["add", "-A"]);
    }

    #[allow(dead_code)] // Only structure needs merge-base commits.
    pub fn commit(&self) {
        self.stage();
        self.git(&["commit", "-qm", "fixture", "--allow-empty"]);
    }
}
