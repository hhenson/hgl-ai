//! Script the Git boundary and exercise the normal worktree, journal and task records.
use super::*;
use std::{
    collections::VecDeque,
    os::unix::process::ExitStatusExt,
    sync::{Arc, Mutex},
};

type Reply = (String, i32, String);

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
    let trees = Trees::with(
        Layout::new(root.path().canonicalize().unwrap()).unwrap(),
        "test",
        &Github::default(),
        git,
    );
    let file: TaskFile =
        serde_json::from_value(serde_json::json!({"seat":"worker","repo":"demo","issue":7,
        "branch":"topic","base":"main","start":"a".repeat(40),"created_at":"start"}))
        .unwrap();
    let dir = trees
        .layout
        .task_dir(&file.seat, &file.task(), false)
        .unwrap();
    std::fs::create_dir_all(dir.join("src/.git")).unwrap();
    std::fs::write(dir.join("src/.git/HEAD"), "ref: refs/heads/topic\n").unwrap();
    write_task(&dir, &file).unwrap();
    Fixture {
        _root: root,
        trees,
        dir,
        file,
        script,
    }
}

#[test]
fn merge_check_fetches_both_tips_and_only_asks_about_non_ancestors() {
    let f = fixture();
    let head = "a".repeat(40);
    let base = "b".repeat(40);
    let refs = format!("{head}\trefs/heads/topic\n{base}\trefs/heads/next/release\n");
    let list = "ls-remote --heads origin refs/heads/topic refs/heads/next/release";
    let fetch = format!("fetch --quiet --no-write-fetch-head --no-tags origin {head} {base}");
    let check = format!("merge-base --is-ancestor {head} {base}");
    let merged = |fallback: fn() -> Result<bool>| {
        f.trees
            .branch_merged("demo", "next/release", "topic", fallback)
    };
    f.script.expect(&[(list, 0, "")]);
    assert!(!merged(|| panic!("absent branch")).unwrap());
    for (code, answer) in [(0, Some(true)), (1, Some(false)), (128, None)] {
        f.script
            .expect(&[(list, 0, &refs), (&fetch, 0, ""), (&check, code, "")]);
        assert_eq!(merged(|| Ok(false)).ok(), answer);
    }
    f.script
        .expect(&[(list, 0, &refs), (&fetch, 0, ""), (&check, 1, "")]);
    assert!(merged(|| Ok(true)).unwrap());
    f.script.expect(&[(list, 0, &refs), (&fetch, 128, "")]);
    let error = merged(|| panic!("fetch failed")).unwrap_err().to_string();
    assert!(error.contains("fetch") && error.contains("128"));
    f.script.done();
}

#[test]
fn remote_failures_report_only_the_cause_and_exit_status() {
    for (message, cause) in [
        (
            "fatal: unable to access repo: The requested URL returned error: 503",
            "HTTP 503",
        ),
        ("fatal: Failed to connect to remote", "failed to connect"),
        ("fatal: operation timed out", "timed out"),
    ] {
        let err = TreeError::Git {
            args: "private".into(),
            code: Some(128),
            stderr: format!("{message}\nprivate"),
        }
        .remote("fetch")
        .to_string();
        assert!(err.contains(cause) && !err.contains("private"), "{err}");
    }
}

#[test]
fn refresh_blocks_overlapping_edits_and_only_fast_forwards_a_clean_path() {
    for (dirty, blocked) in [("?? src/a/file\0", true), ("!! target/cache\0", false)] {
        let f = fixture();
        f.script.expect(&[
            ("rev-parse --verify HEAD", 0, "old"),
            ("merge-base --is-ancestor new old", 1, ""),
            ("diff --name-only", 0, "src/a\0"),
            ("merge-base --is-ancestor old new", 0, ""),
            ("status --porcelain", 0, dirty),
        ]);
        if !blocked {
            f.script
                .expect(&[("merge --ff-only --no-overwrite-ignore --quiet new", 0, "")]);
        }
        let result = f
            .trees
            .refresh_to(&f.dir.join("src"), "topic", "topic", "new")
            .unwrap();
        assert_eq!(matches!(result, Refresh::Blocked { .. }), blocked);
        f.script.done();
    }
}

#[test]
fn adoption_rechecks_the_remote_and_records_only_a_clean_matching_tip() {
    for (moved, dirty) in [(true, false), (false, true), (false, false)] {
        let mut f = fixture();
        let head = "b".repeat(40);
        f.script.expect(&[
            ("symbolic-ref --quiet --short HEAD", 0, "new"),
            ("init --quiet --bare", 0, ""),
            ("config --type=bool --get core.bare", 0, "true"),
            ("remote get-url", 1, ""),
            ("remote add origin", 0, ""),
            ("fetch --quiet origin", 0, ""),
            ("fetch --quiet origin +refs/heads/new", 0, ""),
            (
                "rev-parse --verify refs/remotes/origin/new",
                0,
                if moved { "other" } else { &head },
            ),
        ]);
        if !moved {
            f.script.expect(&[(
                "status --porcelain=v1",
                0,
                if dirty { "?? extra\0" } else { "" },
            )]);
        }
        if !moved && !dirty {
            f.script.expect(&[
                ("rev-parse --verify HEAD", 0, &head),
                ("branch --set-upstream-to=refs/remotes/origin/new", 0, ""),
            ]);
        }
        let result = f.trees.adopt_branch(&f.dir, &mut f.file, "new", &head);
        if moved {
            assert!(result.is_err());
        } else {
            assert_eq!(result.unwrap(), !dirty);
        }
        let recorded = read_task(&f.dir).unwrap();
        assert_eq!(
            recorded.branch.as_deref(),
            Some(if moved || dirty { "topic" } else { "new" })
        );
        assert_eq!(recorded.start == head, !moved && !dirty);
        f.script.done();
    }
}

#[test]
fn stopped_removal_restores_the_record_and_checks_cleanliness_again() {
    let f = fixture();
    let marker = f.dir.join(clean::CLEANING_FILE);
    std::fs::write(
        &marker,
        serde_json::to_vec(&serde_json::json!({"task":f.file,"head":f.file.start})).unwrap(),
    )
    .unwrap();
    std::fs::remove_file(f.dir.join(TASK_FILE)).unwrap();
    std::fs::write(f.dir.join("foreign"), "keep").unwrap();
    assert!(matches!(
        f.trees.resume_clean(&f.dir, &stale::Unknown).unwrap(),
        clean::Clean::Kept(_)
    ));
    assert!(marker.exists());
    std::fs::remove_file(f.dir.join("foreign")).unwrap();
    f.script.expect(&[
        (
            "rev-parse --absolute-git-dir",
            0,
            f.dir.join("src/.git").to_str().unwrap(),
        ),
        ("rev-parse HEAD", 0, &f.file.start),
    ]);
    assert!(
        matches!(f.trees.resume_clean(&f.dir,&stale::Unknown).unwrap(),clean::Clean::Kept(why) if why.contains("no commits"))
    );
    assert!(!marker.exists());
    assert_eq!(read_task(&f.dir).unwrap().start, f.file.start);
    f.script.done();
}
