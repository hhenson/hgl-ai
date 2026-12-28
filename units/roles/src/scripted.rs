//! Script the Git boundary and exercise the normal worktree, journal and task records.
use super::*;
use std::{
    collections::VecDeque,
    os::unix::process::ExitStatusExt,
    sync::{Arc, Mutex},
};

type Reply = (String, i32, String);

/// In place of an exit status: the command does not end by itself.
const SILENT: i32 = -1;

#[derive(Debug, Clone, Default)]
pub(crate) struct Script(Arc<Mutex<VecDeque<Reply>>>);

impl Script {
    pub(crate) fn next(&self, args: &[std::ffi::OsString]) -> std::process::Output {
        let mut script = self.0.lock().unwrap();
        let (expected, code, out) = script
            .pop_front()
            .unwrap_or_else(|| panic!("unexpected Git call {args:?}"));
        let actual = args
            .iter()
            .map(|s| s.to_str().unwrap())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            actual.contains(&expected),
            "expected {expected}, got {actual}"
        );
        std::process::Output {
            status: std::process::ExitStatus::from_raw(code << 8),
            stdout: out.into(),
            stderr: vec![],
        }
    }

    /// Whether this call gets no answer, as [`Script::expect_silence`] has it.
    pub(crate) fn silent(&self, args: &[std::ffi::OsString]) -> bool {
        let silent = matches!(self.0.lock().unwrap().front(), Some((_, SILENT, _)));
        if silent {
            self.next(args);
        }
        silent
    }

    /// The next call is `cmd`, and its forge takes the connection and never answers.
    pub(crate) fn expect_silence(&self, cmd: &str) {
        self.expect(&[(cmd, SILENT, "")]);
    }

    pub(crate) fn expect(&self, steps: &[(&str, i32, &str)]) {
        self.0.lock().unwrap().extend(
            steps
                .iter()
                .map(|(cmd, code, out)| (cmd.to_string(), *code, out.to_string())),
        );
    }

    pub(crate) fn done(&self) {
        assert!(self.0.lock().unwrap().is_empty());
    }
}

pub(crate) struct Fixture {
    _root: tempfile::TempDir,
    pub trees: Trees,
    pub dir: PathBuf,
    pub file: TaskFile,
    pub script: Script,
}

pub(crate) fn fixture() -> Fixture {
    let root = tempfile::tempdir().unwrap();
    let script = Script::default();
    let git = Git {
        script: Some(script.clone()),
        ..Git::default()
    };
    let dir = root.path().to_path_buf();
    let trees = Trees::new(dir.join("src"), git);
    let file: TaskFile =
        serde_json::from_value(serde_json::json!({"seat":"worker","repo":"demo","issue":7,
        "branch":"topic","base":"main","start":"a".repeat(40),"created_at":"start"}))
        .unwrap();
    std::fs::create_dir_all(dir.join("src/.git")).unwrap();
    std::fs::write(dir.join("src/.git/HEAD"), "ref: refs/heads/topic\n").unwrap();
    Fixture {
        _root: root,
        trees,
        dir,
        file,
        script,
    }
}
