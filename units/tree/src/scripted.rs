//! Script the Git boundary and exercise the normal worktree, journal and task records.
use super::*;
use std::{
    collections::VecDeque,
    os::unix::process::ExitStatusExt,
    sync::{Arc, Mutex},
};

type Reply = (String, i32, String, String);

#[derive(Debug, Clone, Default)]
pub(crate) struct Script(Arc<Mutex<VecDeque<Reply>>>);

impl Script {
    pub(crate) fn next(&self, args: &[std::ffi::OsString]) -> std::process::Output {
        let mut script = self.0.lock().unwrap();
        let (expected, code, out, err) = script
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
            stderr: err.into(),
        }
    }

    pub(crate) fn expect(&self, steps: &[(&str, i32, &str)]) {
        self.0.lock().unwrap().extend(
            steps
                .iter()
                .map(|(cmd, code, out)| (cmd.to_string(), *code, out.to_string(), String::new())),
        );
    }

    fn expect_failure(&self, cmd: &str, code: i32, stderr: &str) {
        self.0.lock().unwrap().push_back((
            cmd.to_string(),
            code,
            String::new(),
            stderr.to_string(),
        ));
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
        &Remote::default(),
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

const FETCH: &str = "fetch --quiet origin";
const MOVED: &str =
    "error: cannot lock ref 'refs/remotes/origin/other': is at 2a758d1d but expected 73f904f5";

#[test]
fn a_fetch_retries_a_moved_ref_and_succeeds() {
    let f = fixture();
    let clone = f.trees.layout.clone_dir(&f.file.repo).unwrap();
    f.script
        .expect_failure(FETCH, 1, &format!("remote: counting objects\n{MOVED}"));
    f.script.expect(&[(FETCH, 0, "")]);
    f.trees.fetch_origin(&clone, None).unwrap();
    f.script.done();
}

/// The same case in the words of a newer Git (hgl-ai#7378).
const OLD_VALUE: &str =
    "error: fetching ref refs/remotes/origin/other failed: incorrect old value provided";

#[test]
fn a_clone_is_ready_after_its_fetch_met_another_one() {
    for met in [1, 2] {
        let f = fixture();
        let clone = f.trees.layout.clone_dir(&f.file.repo).unwrap();
        std::fs::create_dir_all(&clone).unwrap();
        std::fs::write(clone.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        f.script.expect(&[
            ("config --type=bool --get core.bare", 0, "true\n"),
            ("remote get-url origin", 0, ""),
            ("remote set-url origin", 0, ""),
        ]);
        for _ in 0..met {
            f.script.expect_failure(FETCH, 1, OLD_VALUE);
        }
        f.script.expect(&[(FETCH, 0, "")]);
        assert_eq!(f.trees.ensure_clone(&f.file.repo).unwrap(), clone);
        f.script.done();
    }
}

#[test]
fn a_fetch_returns_the_fourth_lock_error() {
    let f = fixture();
    let clone = f.trees.layout.clone_dir(&f.file.repo).unwrap();
    let spec = "+refs/heads/topic:refs/remotes/origin/topic";
    let command = format!("{FETCH} {spec}");
    let held = "error: cannot lock ref 'refs/remotes/origin/topic': File exists";
    for last in [held, OLD_VALUE] {
        for met in [MOVED, OLD_VALUE, MOVED, last] {
            f.script.expect_failure(&command, 1, met);
        }
        let result = f.trees.fetch_origin(&clone, Some(spec));
        assert!(
            matches!(result, Err(TreeError::Git { code: Some(1), stderr, .. }) if stderr == last)
        );
    }
    f.script.done();
}

#[test]
fn a_fetch_returns_other_errors_immediately() {
    let f = fixture();
    let clone = f.trees.layout.clone_dir(&f.file.repo).unwrap();
    for message in [
        "fatal: couldn't find remote ref refs/heads/topic",
        "remote: error: cannot lock ref 'refs/heads/topic'\nfatal: remote rejected fetch",
        "remote: error: fetching ref refs/heads/topic failed: incorrect old value provided\nfatal: remote rejected fetch",
        "error: fetching ref refs/remotes/origin/topic failed: refname conflict",
    ] {
        f.script.expect_failure(FETCH, 128, message);
        let result = f.trees.fetch_origin(&clone, None);
        assert!(
            matches!(result, Err(TreeError::Git { code: Some(128), stderr, .. }) if stderr == message)
        );
    }
    f.script.done();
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

/// Only Git's refusal of the move itself, with an operation seen in the checkout, blocks the
/// refresh (hgl-ai#3088).
#[test]
fn a_failure_around_the_move_is_no_blocked_refresh() {
    let begin = [
        ("rev-parse --verify HEAD", 0, "old"),
        ("merge-base --is-ancestor new old", 1, ""),
        ("diff --name-only", 0, "src/a\0"),
        ("merge-base --is-ancestor old new", 0, ""),
        ("status --porcelain", 0, ""),
    ];
    let open = || {
        let f = fixture();
        std::fs::write(f.dir.join("src/.git/MERGE_HEAD"), "").unwrap();
        f.script.expect(&begin);
        f
    };
    let refresh = |f: &Fixture| {
        f.trees
            .refresh_to(&f.dir.join("src"), "topic", "topic", "new")
    };
    for read in [true, false] {
        let f = open();
        let git_dir = f.dir.join("src/.git");
        f.script.expect(&[
            ("merge --ff-only", 128, ""),
            (
                "rev-parse --absolute-git-dir",
                if read { 0 } else { 128 },
                git_dir.to_str().unwrap(),
            ),
        ]);
        let result = refresh(&f);
        if read {
            assert!(matches!(result, Ok(Refresh::Blocked { .. })), "{result:?}");
        } else {
            assert!(matches!(result, Err(TreeError::Git { .. })), "{result:?}");
        }
        f.script.done();
    }
    // A submodule is looked at before the move.
    let f = open();
    std::fs::create_dir(f.dir.join("src/.git/modules")).unwrap();
    let link = format!("160000 {} 0\tsub\0", "a".repeat(40));
    f.script.expect(&[
        ("status --porcelain", 0, ""),
        ("ls-files --stage", 0, &link),
        ("ls-tree", 128, ""),
    ]);
    let result = refresh(&f);
    assert!(matches!(result, Err(TreeError::Git { .. })), "{result:?}");
    f.script.done();
}

#[test]
fn a_failed_ancestry_check_is_no_divergence() {
    let f = fixture();
    f.script.expect(&[
        ("rev-parse --verify HEAD", 0, "old"),
        ("merge-base --is-ancestor new old", 128, ""),
    ]);
    let result = f
        .trees
        .refresh_to(&f.dir.join("src"), "topic", "topic", "new");
    assert!(matches!(result, Err(TreeError::Git { .. })), "{result:?}");
    f.script.done();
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
        f.trees.resume_clean(&f.dir).unwrap(),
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
        matches!(f.trees.resume_clean(&f.dir).unwrap(),clean::Clean::Kept(why) if why.contains("no commits"))
    );
    assert!(!marker.exists());
    assert_eq!(read_task(&f.dir).unwrap().start, f.file.start);
    f.script.done();
}

/// A v3 task tree with its record, as a listing finds it.
pub(crate) fn place(trees: &Trees, issue: u64) -> PathBuf {
    let file: TaskFile = serde_json::from_value(serde_json::json!({"repo":"demo","issue":issue,
        "base":"main","start":"a".repeat(40),"created_at":"start"}))
    .unwrap();
    let dir = trees
        .layout
        .task_dir(&Seat::default(), &file.task(), false)
        .unwrap();
    std::fs::create_dir_all(dir.join("src")).unwrap();
    write_task(&dir, &file).unwrap();
    dir
}

#[test]
fn a_listing_states_the_size_of_each_build_directory() {
    let f = fixture();
    let built = place(&f.trees, 1);
    std::fs::create_dir_all(built.join("build/deep")).unwrap();
    std::fs::write(built.join("build/deep/out"), "12345").unwrap();
    place(&f.trees, 2);
    let linked = place(&f.trees, 3);
    std::os::unix::fs::symlink(built.join("build"), linked.join("build")).unwrap();
    let rows = f.trees.rows_measured(None, tree_sizes).unwrap();
    let built_of = |key: &str| {
        let rows = rows.as_array().unwrap();
        let row = rows.iter().find(|r| r["key"] == key).unwrap();
        assert!(row["size_bytes"].as_u64().unwrap() > 0, "{row}");
        row.get("build_bytes").cloned()
    };
    assert_eq!(built_of("test=demo=1"), Some(5.into()));
    assert_eq!(built_of("test=demo=2"), Some(serde_json::Value::Null));
    assert_eq!(built_of("test=demo=3"), Some(serde_json::Value::Null));
}

#[test]
fn a_tree_gone_by_the_end_of_its_measure_has_no_row() {
    let f = fixture();
    let gone = place(&f.trees, 1);
    let kept = place(&f.trees, 2);
    let rows = f
        .trees
        .rows_measured(None, |dir| {
            if dir == gone {
                std::fs::remove_dir_all(dir).unwrap();
            }
            tree_sizes(dir)
        })
        .unwrap();
    let paths: Vec<_> = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|r| PathBuf::from(r["path"].as_str().unwrap()))
        .collect();
    assert!(!paths.contains(&gone) && paths.contains(&kept), "{paths:?}");
}

#[test]
fn a_listing_states_each_task_places_life() {
    let f = fixture();
    place(&f.trees, 1);
    let second = place(&f.trees, 2);
    std::fs::write(second.with_file_name("life.json"), r#"{"life":70}"#).unwrap();
    let broken = place(&f.trees, 3);
    std::fs::write(broken.with_file_name("life.json"), "{").unwrap();
    let main = f.trees.layout.root().join(".main/demo/src");
    std::fs::create_dir_all(&main).unwrap();
    std::fs::write(main.join(".git"), "gitdir: /nowhere\n").unwrap();
    let rows = f.trees.rows_measured(None, tree_sizes).unwrap();
    let life_of = |key: &str| {
        let rows = rows.as_array().unwrap();
        let row = rows.iter().find(|r| r["key"] == key).unwrap();
        row.get("life").cloned()
    };
    assert_eq!(life_of("test=demo=1"), Some(0.into()));
    assert_eq!(life_of("test=demo=2"), Some(70.into()));
    assert_eq!(life_of("test=demo=3"), None);
    assert_eq!(life_of("test=demo"), None);
    assert_eq!(life_of("test.worker.demo-7"), None);
}
