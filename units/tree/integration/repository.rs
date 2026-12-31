//! Git lifecycle against a local bare "remote" (no network). `tests.toml` selects these
//! cases by the module name `integration`, and leaves them out of the unit step.

use super::testing::{commit, git, remote};
use super::*;

#[cfg(target_os = "linux")]
#[path = "tests/podman.rs"]
mod podman;
#[path = "tests/submodules.rs"]
mod submodules;

struct Env {
    _dir: tempfile::TempDir,
    root: PathBuf,
    git: Git,
    seed: PathBuf,
    trees: Trees,
}

fn env() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let git = git(&root);
    let (_bare, seed) = remote(&git, &root, "demo");
    let remote = Remote {
        clone_url: format!("{}/{{repo}}.git", root.display()),
        branch_prefix: "codex/".into(),
    };
    let trees = Trees::with(
        Layout::new(root.join("work")).unwrap(),
        "build-1",
        &remote,
        git.clone(),
    );
    Env {
        _dir: dir,
        root,
        git,
        seed,
        trees,
    }
}

fn seat(s: &str) -> Seat {
    Seat::new(s).unwrap()
}

fn task(n: u64) -> TaskKey {
    TaskKey {
        repo: "demo".into(),
        issue: n,
    }
}

fn implement(title: &str) -> Create {
    Create::Implement {
        title: title.into(),
        base: None,
    }
}

fn read_only_go_cache(root: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    let leaf = root.join("cache/download/example.com/module/@v");
    std::fs::create_dir_all(&leaf).unwrap();
    let file = leaf.join("v1.0.0.mod");
    std::fs::write(&file, "module example.com/module\n").unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o400)).unwrap();
    let mut dir = leaf.as_path();
    loop {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        if dir == root {
            break;
        }
        dir = dir.parent().unwrap();
    }
}

#[test]
fn pr_binding_recovers_after_upstream_write_and_serializes_retries() {
    let e = env();
    let (worker, task) = (seat("w1"), task(254));
    let made = e
        .trees
        .create(&worker, &task, &implement("Legacy branch"))
        .unwrap();
    let src = made.dir.join("src");
    let branch = "codex/q241b-landing-fence";
    e.git.run(&e.seed, ["checkout", "-b", branch]).unwrap();
    let verdict = commit(&e.git, &e.seed, "first.txt", "first", "first");
    let pushed = commit(&e.git, &e.seed, "remote.txt", "remote", "remote");
    e.git.run(&e.seed, ["push", "origin", branch]).unwrap();
    std::fs::write(src.join("local.txt"), "local").unwrap();
    let pr = Create::PullRequest {
        branch: branch.into(),
        verdict_heads: vec![verdict, pushed.clone()],
        base: None,
    };

    // Stop the first attempt after the fast-forward and upstream change.
    let tmp = made.dir.join("tmp");
    std::fs::remove_dir(&tmp).unwrap();
    std::fs::write(&tmp, "block the temporary directory").unwrap();
    assert!(
        matches!(e.trees.create(&worker, &task, &pr), Err(TreeError::Invalid(reason)) if reason.contains("not the bridge's directory"))
    );
    assert_eq!(read_task(&made.dir).unwrap(), made.file);
    assert_eq!(
        e.git.run(&src, ["rev-parse", "HEAD"]).unwrap().trim(),
        pushed
    );
    assert_eq!(
        e.git
            .run(&src, ["rev-parse", "--symbolic-full-name", "@{u}"])
            .unwrap()
            .trim(),
        format!("refs/remotes/origin/{branch}")
    );
    std::fs::remove_file(tmp).unwrap();

    let restart = || {
        let remote = Remote {
            clone_url: format!("{}/{{repo}}.git", e.root.display()),
            branch_prefix: "codex/".into(),
        };
        Trees::with(
            Layout::new(e.root.join("work")).unwrap(),
            "build-1",
            &remote,
            e.git.clone(),
        )
    };
    let barrier = std::sync::Barrier::new(2);
    let retry = || {
        let trees = restart();
        barrier.wait();
        let rebound = trees.create(&worker, &task, &pr).unwrap();
        assert!(rebound.reused);
        assert_eq!(rebound.dir, made.dir);
        assert_eq!(
            trees.refresh_branch(&rebound.dir, &rebound.file).unwrap(),
            Refresh::Current
        );
        rebound.file
    };
    let file = std::thread::scope(|scope| {
        let a = scope.spawn(retry);
        let b = scope.spawn(retry);
        let file = a.join().unwrap();
        assert_eq!(b.join().unwrap(), file);
        file
    });
    assert_eq!(file.branch.as_deref(), Some(branch));
    assert_eq!(file.local(), made.file.local());
    assert_eq!(
        std::fs::read_to_string(src.join("local.txt")).unwrap(),
        "local"
    );
    assert_eq!(
        e.git
            .run(&src, ["rev-list", "--count", "origin/main..HEAD"])
            .unwrap()
            .trim(),
        "2"
    );
    let new = e.trees.create(&seat("w2"), &task, &pr).unwrap();
    assert!(!new.reused);
    assert_eq!(new.file.start, pushed);
    assert_eq!(new.pushed_pr_head, Some(pushed));
}

#[test]
fn implementor_tree_on_a_new_branch() {
    let e = env();
    let c = e
        .trees
        .create_for(
            &seat("w1"),
            &task(980),
            &implement("[claude] Assign: demo#980 Fix the thing"),
            42,
            &|| None,
        )
        .unwrap();
    assert!(!c.reused);
    assert_eq!(c.file.seq, Some(42), "the note that made the tree");
    let work = e.root.join("work");
    assert_eq!(c.dir, work.join("w1/demo-980"));
    for sub in ["src/README", "tmp", "build", "task.json"] {
        assert!(c.dir.join(sub).exists(), "{sub}");
    }
    assert_eq!(c.file.branch.as_deref(), Some("codex/q980-fix-the-thing"));
    assert_eq!(c.file.base, "origin/main");
    assert_eq!(c.file.start, c.file.main.clone().unwrap());
    let src = c.dir.join("src");
    assert_eq!(
        e.git
            .run(&src, ["branch", "--show-current"])
            .unwrap()
            .trim(),
        "codex/q980-fix-the-thing"
    );
    let upstream = e
        .git
        .output(&src, ["rev-parse", "--abbrev-ref", "@{u}"])
        .unwrap();
    assert!(
        !upstream.ok,
        "a new branch tracks nothing, so `git push` cannot hit main"
    );
    assert_eq!(c.record.key(), "build-1.w1.demo-980");
    assert!(c.record.size_bytes > 0);
    assert!(work.join("clones/demo/HEAD").is_file());

    let again = e
        .trees
        .create_for(
            &seat("w1"),
            &task(980),
            &implement("other title"),
            50,
            &|| panic!("a kept tree asks for no title"),
        )
        .unwrap();
    assert!(again.reused);
    assert_eq!(again.file.seq, Some(42), "a kept tree keeps its own");
    assert_eq!(again.file, c.file);
    assert_eq!(read_task(&c.dir).unwrap(), c.file);
}

#[test]
fn a_pushed_branch_is_resumed() {
    let e = env();
    e.git
        .run(
            &e.seed,
            ["checkout", "--quiet", "-b", "codex/7-first-title"],
        )
        .unwrap();
    let pushed = commit(&e.git, &e.seed, "work.txt", "w\n", "work");
    e.git
        .run(
            &e.seed,
            ["push", "--quiet", "origin", "codex/7-first-title"],
        )
        .unwrap();
    let c = e
        .trees
        .create(&seat("w2"), &task(7), &implement("A different title"))
        .unwrap();
    assert_eq!(c.file.branch.as_deref(), Some("codex/7-first-title"));
    let src = c.dir.join("src");
    assert_eq!(
        e.git.run(&src, ["rev-parse", "HEAD"]).unwrap().trim(),
        pushed
    );
    assert_eq!(
        e.git
            .run(&src, ["rev-parse", "--abbrev-ref", "@{u}"])
            .unwrap()
            .trim(),
        "origin/codex/7-first-title"
    );
}

#[test]
fn review_tree_merges_head_onto_main() {
    let e = env();
    e.git
        .run(&e.seed, ["checkout", "--quiet", "-b", "feature"])
        .unwrap();
    let head = commit(&e.git, &e.seed, "feature.txt", "f\n", "feature");
    e.git
        .run(&e.seed, ["push", "--quiet", "origin", "feature"])
        .unwrap();
    e.git.run(&e.seed, ["checkout", "--quiet", "main"]).unwrap();
    let main = commit(&e.git, &e.seed, "main.txt", "m\n", "main moves");
    e.git
        .run(&e.seed, ["push", "--quiet", "origin", "main"])
        .unwrap();

    let c = e
        .trees
        .create(
            &seat("r1"),
            &task(919),
            &Create::Review {
                head: head.clone(),
                base: None,
                stamp: None,
            },
        )
        .unwrap();
    assert_eq!(c.dir, e.root.join("work/r1/demo-919-review"));
    assert!(c.file.conflicts.is_empty());
    assert_eq!(c.file.main.as_deref(), Some(main.as_str()));
    assert_eq!(c.file.branch, None);
    assert_eq!(c.record.key(), "build-1.r1.demo-919-review");
    let src = c.dir.join("src");
    assert!(src.join("feature.txt").exists() && src.join("main.txt").exists());
    assert!(
        e.git
            .check(&src, ["merge-base", "--is-ancestor", &head, "HEAD"])
            .unwrap()
    );
    assert!(
        e.git
            .check(&src, ["merge-base", "--is-ancestor", &main, "HEAD"])
            .unwrap()
    );
    assert!(
        e.git
            .run(&src, ["branch", "--show-current"])
            .unwrap()
            .trim()
            .is_empty(),
        "detached"
    );

    assert!(matches!(
        e.trees.create(
            &seat("r1"),
            &task(919),
            &Create::Review {
                head,
                base: None,
                stamp: None
            }
        ),
        Err(TreeError::Exists(_))
    ));
    // Untouched, the bridge's own merge commit is not salvaged.
    let rm = e
        .trees
        .remove(&seat("r1"), &task(919), true)
        .unwrap()
        .unwrap();
    assert_eq!(rm.salvage, None);
    assert!(!rm.dir.exists());
}

#[test]
fn review_conflict_is_a_result_not_an_error() {
    let e = env();
    e.git
        .run(&e.seed, ["checkout", "--quiet", "-b", "clash"])
        .unwrap();
    let head = commit(&e.git, &e.seed, "README", "theirs\n", "clash");
    e.git
        .run(&e.seed, ["push", "--quiet", "origin", "clash"])
        .unwrap();
    e.git.run(&e.seed, ["checkout", "--quiet", "main"]).unwrap();
    commit(&e.git, &e.seed, "README", "ours\n", "main edit");
    e.git
        .run(&e.seed, ["push", "--quiet", "origin", "main"])
        .unwrap();

    let c = e
        .trees
        .create(
            &seat("r1"),
            &task(5),
            &Create::Review {
                head: head.clone(),
                base: None,
                stamp: None,
            },
        )
        .unwrap();
    assert_eq!(c.file.conflicts, vec!["README".to_string()]);
    let src = c.dir.join("src");
    assert_eq!(e.git.run(&src, ["rev-parse", "HEAD"]).unwrap().trim(), head);
    assert!(
        e.git
            .run(&src, ["status", "--porcelain"])
            .unwrap()
            .trim()
            .is_empty()
    );
}

/// hgl-ai#1798: the request's earlier head is in the tree's clone, so `git diff EARLIER
/// HEAD` runs with no fetch; one the remote no longer has leaves the round and the tree.
#[test]
fn review_tree_fetches_the_earlier_head_of_the_stamp() {
    use crate::ReviewStamp;
    let stamp = |earlier: &str| ReviewStamp {
        earlier: Some(earlier.to_string()),
        fields: serde_json::json!({"round":2}).as_object().unwrap().clone(),
    };
    let e = env();
    // The earlier head is on a branch of its own, not under the head: only a fetch brings it.
    e.git
        .run(&e.seed, ["checkout", "--quiet", "-b", "old"])
        .unwrap();
    let earlier = commit(&e.git, &e.seed, "old.txt", "o\n", "first try");
    e.git
        .run(&e.seed, ["push", "--quiet", "origin", "old"])
        .unwrap();
    e.git.run(&e.seed, ["checkout", "--quiet", "main"]).unwrap();
    e.git
        .run(&e.seed, ["checkout", "--quiet", "-b", "feature"])
        .unwrap();
    let head = commit(&e.git, &e.seed, "feature.txt", "f\n", "fix");
    e.git
        .run(&e.seed, ["push", "--quiet", "origin", "feature"])
        .unwrap();

    let c = e
        .trees
        .create(
            &seat("r1"),
            &task(920),
            &Create::Review {
                head: head.clone(),
                base: None,
                stamp: Some(stamp(&earlier)),
            },
        )
        .unwrap();
    assert!(c.file.earlier_fetched);
    assert_eq!(c.file.stamp, Some(stamp(&earlier)));
    let diff = e
        .git
        .run(&c.dir.join("src"), ["diff", "--name-only", &earlier, &head])
        .unwrap();
    assert!(
        diff.contains("old.txt") && diff.contains("feature.txt"),
        "{diff}"
    );
    let written: crate::task_tree::TaskFile =
        serde_json::from_str(&std::fs::read_to_string(c.dir.join("task.json")).unwrap()).unwrap();
    assert_eq!(written.stamp, Some(stamp(&earlier)));
    assert!(written.earlier_fetched);

    // An earlier head no remote has: the tree is made, the round is kept, the fetch is said
    // not to have happened.
    let gone = "0123456789abcdef0123456789abcdef01234567";
    let c = e
        .trees
        .create(
            &seat("r2"),
            &task(920),
            &Create::Review {
                head,
                base: None,
                stamp: Some(stamp(gone)),
            },
        )
        .unwrap();
    assert!(!c.file.earlier_fetched);
    assert_eq!(
        c.file.stamp.as_ref().map(|s| &s.fields["round"]),
        Some(&serde_json::json!(2))
    );
}

#[test]
fn missing_head_fails_and_leaves_nothing() {
    let e = env();
    let head = "0123456789abcdef0123456789abcdef01234567".to_string();
    let r = e.trees.create(
        &seat("r1"),
        &task(6),
        &Create::Review {
            head,
            base: None,
            stamp: None,
        },
    );
    assert!(matches!(r, Err(TreeError::MissingCommit(_))), "{r:?}");
    assert!(!e.root.join("work/r1/demo-6-review").exists());
}

#[test]
fn clean_removal_frees_everything() {
    let e = env();
    let c = e
        .trees
        .create(&seat("w1"), &task(1), &implement("one"))
        .unwrap();
    let src = c.dir.join("src");
    commit(&e.git, &src, "pushed.txt", "p\n", "pushed");
    e.git
        .run(&src, ["push", "--quiet", "-u", "origin", "HEAD"])
        .unwrap();
    let rm = e
        .trees
        .remove(&seat("w1"), &task(1), false)
        .unwrap()
        .unwrap();
    assert_eq!(rm.salvage, None);
    assert_eq!(rm.key, "build-1.w1.demo-1");
    assert_eq!(rm.branch.as_deref(), Some("codex/q1-one"));
    assert_eq!(rm.local_branch.as_deref(), Some("codex/q1-one"));
    assert!(rm.freed_bytes > 0);
    assert!(!c.dir.exists());
    let clone = e.root.join("work/clones/demo");
    assert!(
        !e.git
            .check(
                &clone,
                [
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    "refs/heads/codex/q1-one"
                ]
            )
            .unwrap()
    );
    assert_eq!(
        e.git
            .run(&clone, ["worktree", "list"])
            .unwrap()
            .lines()
            .count(),
        1
    );
    assert!(
        e.trees
            .remove(&seat("w1"), &task(1), false)
            .unwrap()
            .is_none()
    );
}

#[test]
fn removal_deletes_read_only_go_caches_without_following_links() {
    use std::os::unix::fs::PermissionsExt as _;
    let e = env();
    let c = e
        .trees
        .create(&seat("w1"), &task(10), &implement("Read-only caches"))
        .unwrap();
    let outside = e.root.join("outside-read-only");
    std::fs::create_dir(&outside).unwrap();
    let outside_file = outside.join("kept");
    std::fs::write(&outside_file, "keep me").unwrap();
    std::fs::set_permissions(&outside_file, std::fs::Permissions::from_mode(0o400)).unwrap();
    std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o500)).unwrap();
    std::fs::create_dir(c.dir.join("go-mod-cache")).unwrap();
    std::os::unix::fs::symlink(&outside, c.dir.join("go-mod-cache/external")).unwrap();
    read_only_go_cache(&c.dir.join("go-mod-cache"));
    read_only_go_cache(&c.dir.join("src/tmp/go-mod-cache"));

    e.trees.remove(&seat("w1"), &task(10), false).unwrap();

    assert!(!c.dir.exists());
    assert_eq!(
        std::fs::metadata(&outside).unwrap().permissions().mode() & 0o777,
        0o500
    );
    assert_eq!(
        std::fs::metadata(&outside_file)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o400
    );
    assert_eq!(std::fs::read_to_string(&outside_file).unwrap(), "keep me");
    std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o700)).unwrap();
}

/// hgl-ai#1309: a read-only remote-jobs test directory left under a task tree's `tmp/`
/// (mode 0500) is removed by both `Trees::remove` and `Trees::remove_if_clean`, without
/// altering anything linked outside the tree.
#[test]
fn removal_deletes_read_only_test_job_directories_in_tmp() {
    use std::os::unix::fs::PermissionsExt as _;
    struct RestoreMode(PathBuf);
    impl Drop for RestoreMode {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
        }
    }
    let e = env();
    let outside = e.root.join("outside-jobs-target");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("kept"), "keep me").unwrap();
    std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o500)).unwrap();
    let _restore_outside = RestoreMode(outside.clone());

    let plant = |tree_dir: &Path| {
        let jobs = tree_dir.join("tmp/hb123/remote/jobs");
        let leftover = jobs.join("20261126-000000-000000/src");
        std::fs::create_dir_all(&leftover).unwrap();
        std::fs::write(leftover.join("main.c"), "int main(void) { return 0; }\n").unwrap();
        std::os::unix::fs::symlink(&outside, jobs.join("external")).unwrap();
        std::fs::set_permissions(&jobs, std::fs::Permissions::from_mode(0o500)).unwrap();
    };

    let c = e
        .trees
        .create(&seat("w1"), &task(1309), &implement("Read-only tmp jobs"))
        .unwrap();
    plant(&c.dir);
    e.trees.remove(&seat("w1"), &task(1309), false).unwrap();
    assert!(!c.dir.exists());

    let (dir, _h) = pushed_tree(&e, 1310);
    plant(&dir);
    let listed = read_task(&dir).unwrap();
    let Clean::Removed(_, record) = e.trees.remove_if_clean(&dir, &listed).unwrap() else {
        panic!("expected clean removal of tree with read-only tmp job dir");
    };
    assert_eq!(e.trees.finish_removal(&dir, &record).unwrap(), None);
    assert!(!dir.exists());
    assert_eq!(
        std::fs::metadata(&outside).unwrap().permissions().mode() & 0o777,
        0o500
    );
    assert_eq!(
        std::fs::read_to_string(outside.join("kept")).unwrap(),
        "keep me"
    );
}

#[test]
fn dirty_removal_salvages_a_patch() {
    let e = env();
    let c = e
        .trees
        .create(&seat("w1"), &task(2), &implement("two"))
        .unwrap();
    let src = c.dir.join("src");
    commit(&e.git, &src, "local.txt", "unpushed work\n", "unpushed");
    std::fs::write(src.join("README"), "edited\n").unwrap();
    std::fs::write(src.join("new.txt"), "untracked\n").unwrap();
    let rm = e
        .trees
        .remove(&seat("w1"), &task(2), false)
        .unwrap()
        .unwrap();
    let patch = rm.salvage.expect("salvaged");
    assert!(patch.starts_with(e.root.join("work/salvage")));
    let name = patch.file_name().unwrap().to_string_lossy().into_owned();
    assert!(
        name.starts_with("w1-demo-2-") && name.ends_with("Z.patch"),
        "{name}"
    );
    let text = std::fs::read_to_string(&patch).unwrap();
    for needle in [
        "unpushed commits: 1",
        "Subject: [PATCH] unpushed",
        "+unpushed work",
        "+edited",
        "+untracked",
    ] {
        assert!(text.contains(needle), "{needle} in\n{text}");
    }
    assert!(!c.dir.exists());
}

#[test]
fn listing_includes_partial_trees() {
    let e = env();
    e.trees
        .create(&seat("w1"), &task(3), &implement("three"))
        .unwrap();
    std::fs::create_dir_all(e.root.join("work/w1/demo-4/src")).unwrap();
    e.trees.ensure_inbox(&seat("w1")).unwrap();
    let l = e.trees.list().unwrap();
    let keys: Vec<String> = l.iter().map(|t| t.record.key()).collect();
    assert_eq!(keys, vec!["build-1.w1.demo-3", "build-1.w1.demo-4"]);
    assert!(
        l[0].file.is_some() && l[1].file.is_none(),
        "a partial tree is listed too"
    );
}

#[test]
fn removal_refuses_a_link_out_of_work_root() {
    let e = env();
    let outside = e.root.join("outside");
    std::fs::create_dir_all(outside.join("src")).unwrap();
    std::fs::create_dir_all(e.root.join("work/w1")).unwrap();
    std::os::unix::fs::symlink(&outside, e.root.join("work/w1/demo-9")).unwrap();
    assert!(matches!(
        e.trees.remove(&seat("w1"), &task(9), false),
        Err(TreeError::Escape(_))
    ));
    assert!(outside.join("src").exists());
}

/// Carbon's check 7a (hgl-ai PR 1): a git killed in the tree left `index.lock`; the tree is
/// still salvaged and removed, and the lock no longer stops git in it.
#[test]
fn a_stale_index_lock_does_not_stop_the_removal() {
    // Isolate PATH changes from other tests, and exercise launchd's restricted PATH on macOS.
    #[cfg(target_os = "macos")]
    if std::env::var_os("HGL_TREE_LOCK_CHILD").is_none() {
        let path = std::env::join_paths(
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
                .filter(|p| p != std::path::Path::new("/usr/sbin")),
        )
        .unwrap();
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "integration::a_stale_index_lock_does_not_stop_the_removal",
            ])
            .env("PATH", path)
            .env("HGL_TREE_LOCK_CHILD", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        return;
    }
    // A stale lock must qualify for cleanup even with incomplete process visibility.
    let stale_lock = |path: &Path| {
        let file = std::fs::File::create(path).unwrap();
        file.set_modified(std::time::UNIX_EPOCH).unwrap();
        file
    };
    let e = env();
    let c = e
        .trees
        .create(&seat("w1"), &task(1), &implement("One"))
        .unwrap();
    let src = c.dir.join("src");
    std::fs::write(src.join("dirty.txt"), "wip\n").unwrap();
    let gitdir = git_dir(&src).unwrap();
    drop(stale_lock(&gitdir.join("index.lock")));
    let rm = e
        .trees
        .remove(&seat("w1"), &task(1), false)
        .unwrap()
        .unwrap();
    let text = std::fs::read_to_string(rm.salvage.expect("salvaged")).unwrap();
    assert!(text.contains("+wip"), "{text}");
    assert!(!c.dir.exists());
    assert!(!gitdir.exists(), "the worktree's metadata went too");

    // A kept tree with a stale lock: cleared when the next turn's tree is prepared.
    let c = e
        .trees
        .create(&seat("w1"), &task(2), &implement("Two"))
        .unwrap();
    let lock = git_dir(&c.dir.join("src")).unwrap().join("index.lock");
    drop(stale_lock(&lock));
    let again = e
        .trees
        .create(&seat("w1"), &task(2), &implement("Two"))
        .unwrap();
    assert!(again.reused);
    assert!(!lock.exists());
    assert!(again.record.size_bytes > 0, "a kept tree is measured too");
    // A live holder keeps the lock in place even past the age guard.
    let _held = stale_lock(&lock);
    assert!(!clear_stale_index_lock(&c.dir.join("src")));
    assert!(lock.exists());
}

/// Carbon's check 7b: the task moves to another seat of the same host (ROLE-15) while the
/// first still has its branch checked out: the new seat's tree shares the branch.
#[test]
fn a_task_moved_to_another_seat_of_the_host_keeps_its_branch() {
    let e = env();
    let w2 = e
        .trees
        .create(&seat("w2"), &task(3), &implement("Three"))
        .unwrap();
    commit(
        &e.git,
        &w2.dir.join("src"),
        "w2.txt",
        "w2 work\n",
        "w2 work",
    );
    let w1 = e
        .trees
        .create(&seat("w1"), &task(3), &implement("A sendback title"))
        .unwrap();
    assert_eq!(w1.file.branch, w2.file.branch);
    assert_eq!(w1.file.branch.as_deref(), Some("codex/q3-three"));
    // TREE-START (hgl-ai#89): nothing local chooses the commit. The branch is not on
    // origin, so w1 starts at the base; w2's unpushed work stays in w2's tree.
    assert!(!w1.dir.join("src/w2.txt").exists());
    assert_eq!(
        w1.file.start,
        e.git
            .run(&e.seed, ["rev-parse", "origin/main"])
            .unwrap()
            .trim()
    );
    assert!(w2.dir.join("src/w2.txt").exists());
    // hgl-ai#55: the second tree has a local branch of its own, pushing to the task's.
    assert_eq!(w1.file.local(), Some("codex/q3-three@w1"));
    assert_eq!(w2.file.local(), Some("codex/q3-three"));
    // The first seat's removal leaves the branch the second still uses.
    let rm = e
        .trees
        .remove(&seat("w2"), &task(3), false)
        .unwrap()
        .unwrap();
    assert_eq!(rm.local_branch.as_deref(), Some("codex/q3-three"));
    assert_eq!(
        e.git
            .run(&w1.dir.join("src"), ["branch", "--show-current"])
            .unwrap()
            .trim(),
        "codex/q3-three@w1"
    );
    let clone = e.root.join("work/clones/demo");
    let heads = e.trees.local_heads(&clone).unwrap();
    assert_eq!(heads, ["codex/q3-three@w1"], "w2's went with it");
    let rm = e
        .trees
        .remove(&seat("w1"), &task(3), false)
        .unwrap()
        .unwrap();
    assert_eq!(
        (rm.branch.as_deref(), rm.local_branch.as_deref()),
        (Some("codex/q3-three"), Some("codex/q3-three@w1")),
        "hgl-ai#89: the local branch deleted is the tree's own"
    );
    assert!(e.trees.local_heads(&clone).unwrap().is_empty());
}

/// Carbon's check 7c: branches named as docs/work.md says (`codex/q<issue>-<short-name>`)
/// are made and resumed, and so are older `codex/<issue>-<slug>` ones.
#[test]
fn q_branches_and_older_ones_are_resumed() {
    let e = env();
    for (issue, branch) in [(980, "codex/q980-fix"), (981, "codex/981-older")] {
        e.git
            .run(
                &e.seed,
                ["checkout", "--quiet", "-B", branch, "origin/main"],
            )
            .unwrap();
        let pushed = commit(&e.git, &e.seed, "q.txt", &format!("{branch}\n"), "q work");
        e.git
            .run(&e.seed, ["push", "--quiet", "origin", branch])
            .unwrap();
        let c = e
            .trees
            .create(&seat("w1"), &task(issue), &implement("Sendback title"))
            .unwrap();
        assert_eq!(c.file.branch.as_deref(), Some(branch));
        assert_eq!(c.file.start, pushed);
    }
}

/// hgl-ai#27: a new branch is named from the issue's title, every word kept; the title is
/// asked for only when no `q<issue>-*` branch exists, on the remote or on this host.
#[test]
fn only_a_new_branch_asks_for_the_issue_title() {
    let e = env();
    let asked = std::cell::Cell::new(0);
    let title = |t: &'static str| {
        let asked = &asked;
        move || {
            asked.set(asked.get() + 1);
            Some(t.to_string())
        }
    };
    let note = implement("Class: standard (docs/roles.md §3)");
    let c = e
        .trees
        .create_for(
            &seat("w1"),
            &task(7),
            &note,
            1,
            &title("[T; N] array literals"),
        )
        .unwrap();
    assert_eq!(
        c.file.branch.as_deref(),
        Some("codex/q7-t-n-array-literals")
    );
    assert_eq!(asked.get(), 1);

    // Unknown: the note's line names it.
    let c = e
        .trees
        .create_for(&seat("w1"), &task(8), &note, 2, &|| None)
        .unwrap();
    assert_eq!(
        c.file.branch.as_deref(),
        Some("codex/q8-class-standard-docs-roles-md-3")
    );

    // Pushed under another name: resumed, nothing asked.
    e.git
        .run(
            &e.seed,
            [
                "checkout",
                "--quiet",
                "-B",
                "codex/q9-old-title",
                "origin/main",
            ],
        )
        .unwrap();
    commit(&e.git, &e.seed, "q9.txt", "q9\n", "q9 work");
    e.git
        .run(&e.seed, ["push", "--quiet", "origin", "codex/q9-old-title"])
        .unwrap();
    let c = e
        .trees
        .create_for(&seat("w1"), &task(9), &note, 3, &title("New title"))
        .unwrap();
    assert_eq!(c.file.branch.as_deref(), Some("codex/q9-old-title"));
    assert_eq!(asked.get(), 1, "a pushed branch asks for no title");

    // Made on this host and not pushed (the task moved to another seat): kept, nothing asked.
    let c = e
        .trees
        .create_for(&seat("w2"), &task(7), &note, 4, &title("Renamed"))
        .unwrap();
    assert_eq!(
        c.file.branch.as_deref(),
        Some("codex/q7-t-n-array-literals")
    );
    assert_eq!(asked.get(), 1, "a local branch asks for no title");
}

/// Carbon's check 7d: a repository whose name cannot be a bucket key part (`.github`) is
/// refused before any tree is made.
#[test]
fn a_leading_dot_repository_is_refused_before_a_tree() {
    let e = env();
    remote(&e.git, &e.root, ".github");
    let t = TaskKey {
        repo: ".github".into(),
        issue: 5,
    };
    assert!(matches!(
        e.trees.create(&seat("w1"), &t, &implement("CI")),
        Err(TreeError::Invalid(_))
    ));
    assert!(!e.root.join("work/w1").join(".github-5").exists());
}

/// `git status --porcelain` of a tree's checkout.
fn status(e: &Env, src: &Path) -> String {
    e.git.run(src, ["status", "--porcelain"]).unwrap()
}

fn head(e: &Env, src: &Path) -> String {
    e.git
        .run(src, ["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_string()
}

fn push(e: &Env, src: &Path, branch: &str) {
    e.git
        .run(
            src,
            ["push", "--quiet", "origin", &format!("HEAD:{branch}")],
        )
        .unwrap();
}

/// hgl-ai#55: a kept tree takes the commits the seat the task moved to pushed in between,
/// from another clone, keeping its own changes; a branch never pushed, or ahead, is left;
/// one that has diverged is blocked, naming the files both sides changed.
#[test]
fn a_kept_tree_fast_forwards_to_its_pushed_branch() {
    let e = env();
    let c = e
        .trees
        .create(&seat("w1"), &task(55), &implement("Kept"))
        .unwrap();
    let f = c.file.clone();
    let src = c.dir.join("src");
    let refresh = || e.trees.refresh_branch(&c.dir, &f).unwrap();
    assert_eq!(refresh(), Refresh::Current, "not pushed");
    let branch = f.branch.clone().unwrap();
    commit(&e.git, &src, "w1.txt", "w1\n", "w1's work");
    push(&e, &src, &branch);
    // The interim seat, in another clone, pushes on the same branch.
    e.git.run(&e.seed, ["fetch", "--quiet", "origin"]).unwrap();
    e.git
        .run(
            &e.seed,
            [
                "checkout",
                "--quiet",
                "-b",
                &branch,
                &format!("origin/{branch}"),
            ],
        )
        .unwrap();
    let theirs = commit(&e.git, &e.seed, "w2.txt", "w2\n", "w2's work");
    e.git
        .run(&e.seed, ["push", "--quiet", "origin", &branch])
        .unwrap();
    // Changes of w1's own in other files are kept.
    std::fs::write(src.join("mine.txt"), "mine\n").unwrap();
    std::fs::write(src.join("w1.txt"), "w1, uncommitted\n").unwrap();
    assert_eq!(refresh(), Refresh::Forwarded(theirs.clone()));
    assert_eq!(head(&e, &src), theirs);
    assert_eq!(std::fs::read_to_string(src.join("w2.txt")).unwrap(), "w2\n");
    assert_eq!(status(&e, &src), " M w1.txt\n?? mine.txt\n");
    e.git.run(&src, ["checkout", "--", "w1.txt"]).unwrap();
    std::fs::remove_file(src.join("mine.txt")).unwrap();
    assert_eq!(refresh(), Refresh::Current, "up to date");
    let ours = commit(&e.git, &src, "w1b.txt", "w1b\n", "w1 again");
    assert_eq!(
        refresh(),
        Refresh::Current,
        "ahead: unpushed work of its own"
    );
    // Diverged: both sides commit; the tree keeps its own and is blocked.
    commit(&e.git, &e.seed, "w1b.txt", "w2b\n", "w2 again");
    e.git
        .run(&e.seed, ["push", "--quiet", "origin", &branch])
        .unwrap();
    match refresh() {
        Refresh::Blocked { why, files, .. } => {
            assert!(why.contains("diverged"), "{why}");
            assert_eq!(files, ["w1b.txt"]);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(head(&e, &src), ours);
    assert_eq!(status(&e, &src), "");
}

/// The controller's decision on PR 75: two trees of one host never share a local branch.
/// Each moves only by its own actions; the kept one fast-forwards to what the other pushed,
/// files and index, and a change of its own the pushed commits would overwrite blocks it.
#[test]
fn trees_of_one_host_have_branches_of_their_own() {
    let e = env();
    let w1 = e
        .trees
        .create(&seat("w1"), &task(56), &implement("Shared"))
        .unwrap();
    let src1 = w1.dir.join("src");
    let branch = w1.file.branch.clone().unwrap();
    commit(&e.git, &src1, "a.txt", "w1\n", "w1's work");
    push(&e, &src1, &branch);
    let w2 = e
        .trees
        .create(&seat("w2"), &task(56), &implement("Shared"))
        .unwrap();
    let src2 = w2.dir.join("src");
    let own = format!("{branch}@w2");
    assert_eq!(
        (w2.file.branch.as_deref(), w2.file.local()),
        (Some(branch.as_str()), Some(own.as_str()))
    );
    assert_eq!(head(&e, &src2), head(&e, &src1), "from the pushed branch");
    assert_eq!(
        e.git
            .run(&src2, ["rev-parse", "--abbrev-ref", "@{u}"])
            .unwrap()
            .trim(),
        format!("origin/{branch}")
    );
    // Both commit; neither moves the other.
    let w1_head = commit(&e.git, &src1, "c.txt", "w1 local\n", "w1 local");
    let theirs = commit(&e.git, &src2, "b.txt", "w2\n", "w2's work");
    assert_eq!(head(&e, &src1), w1_head);
    assert_eq!(
        (status(&e, &src1), status(&e, &src2)),
        (String::new(), String::new())
    );
    e.git
        .run(&src1, ["reset", "--quiet", "--hard", "HEAD~"])
        .unwrap();
    push(&e, &src2, &branch);
    std::fs::write(src1.join("mine.txt"), "mine\n").unwrap();
    assert_eq!(
        e.trees.refresh_branch(&w1.dir, &w1.file).unwrap(),
        Refresh::Forwarded(theirs.clone())
    );
    assert_eq!(head(&e, &src1), theirs);
    assert_eq!(std::fs::read_to_string(src1.join("b.txt")).unwrap(), "w2\n");
    assert_eq!(status(&e, &src1), "?? mine.txt\n", "only w1's own change");
    std::fs::remove_file(src1.join("mine.txt")).unwrap();

    // w2 pushes a change to a file w1 has an uncommitted change in: blocked, nothing lost.
    std::fs::write(src1.join("b.txt"), "w1's own\n").unwrap();
    commit(&e.git, &src2, "b.txt", "w2 again\n", "w2 again");
    push(&e, &src2, &branch);
    match e.trees.refresh_branch(&w1.dir, &w1.file).unwrap() {
        Refresh::Blocked { why, files, .. } => {
            assert!(why.contains("uncommitted"), "{why}");
            assert_eq!(files, ["b.txt"]);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(head(&e, &src1), theirs, "left as it was");
    assert_eq!(
        std::fs::read_to_string(src1.join("b.txt")).unwrap(),
        "w1's own\n"
    );
    e.git
        .run(&src1, ["checkout", "--quiet", "--", "b.txt"])
        .unwrap();

    // hgl-ai#89: an untracked file in a new untracked directory, which the pushed commits
    // add: blocked by the pre-check, not failed by the fast-forward.
    std::fs::create_dir(src1.join("new")).unwrap();
    std::fs::write(src1.join("new/d.txt"), "w1's own\n").unwrap();
    std::fs::create_dir(src2.join("new")).unwrap();
    commit(&e.git, &src2, "new/d.txt", "w2\n", "w2 adds a dir");
    push(&e, &src2, &branch);
    match e.trees.refresh_branch(&w1.dir, &w1.file).unwrap() {
        Refresh::Blocked { why, files, .. } => {
            assert!(why.contains("uncommitted"), "{why}");
            assert_eq!(files, ["new/d.txt"]);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        std::fs::read_to_string(src1.join("new/d.txt")).unwrap(),
        "w1's own\n"
    );
}

/// #47's branch reuse never takes a tree's own `<branch>@<seat>` for the task's branch,
/// even one pushed by mistake.
#[test]
fn a_seats_own_branch_is_not_the_tasks() {
    let e = env();
    e.git
        .run(
            &e.seed,
            [
                "push",
                "--quiet",
                "origin",
                "HEAD:refs/heads/codex/q57-old@w2",
            ],
        )
        .unwrap();
    let c = e
        .trees
        .create(
            &seat("w1"),
            &task(57),
            &implement("[claude] Assign: demo#57 New"),
        )
        .unwrap();
    assert_eq!(c.file.branch.as_deref(), Some("codex/q57-new"));
    assert_eq!(c.file.local_branch, None);
}

#[test]
fn clone_lock_child() {
    let Some(path) = std::env::var_os("HGL_TEST_CLONE_LOCK") else {
        return;
    };
    let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    let acquired = file.try_lock().is_ok();
    assert_eq!(acquired, std::env::var_os("HGL_TEST_EXPECT_LOCK").is_some());
}

#[test]
fn removal_without_clone_does_not_touch_enclosing_repository() {
    let e = env();
    e.git.run(&e.seed, ["branch", "keep-me"]).unwrap();
    let root = e.seed.join("nested:work");
    let trees = Trees::with(
        Layout::new(&root).unwrap(),
        "host",
        &Remote::default(),
        e.git.clone(),
    );
    assert!(
        trees
            .remove(&seat("w1"), &task(12), false)
            .unwrap()
            .is_none()
    );
    assert!(!root.join("clones").exists(), "no-op must not lock");
    let dir = trees
        .layout
        .task_dir(&seat("w1"), &task(12), false)
        .unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(TASK_FILE), r#"{"seat":"w1","repo":"demo","issue":12,"branch":"keep-me","base":"main","start":"x","created_at":"now"}"#).unwrap();
    let clone = trees.layout.clone_dir("demo").unwrap();
    std::fs::create_dir_all(&clone).unwrap();
    assert!(e.git.check(&clone, ["rev-parse", "--git-dir"]).unwrap());
    assert!(!trees.git.check(&clone, ["rev-parse", "--git-dir"]).unwrap());
    let before = e
        .git
        .run(&e.seed, ["worktree", "list", "--porcelain"])
        .unwrap();
    trees
        .remove(&seat("w1"), &task(12), false)
        .unwrap()
        .unwrap();
    assert!(
        e.git
            .check(
                &e.seed,
                ["show-ref", "--verify", "--quiet", "refs/heads/keep-me"]
            )
            .unwrap()
    );
    assert_eq!(
        before,
        e.git
            .run(&e.seed, ["worktree", "list", "--porcelain"])
            .unwrap()
    );
}

#[test]
fn clone_lock_serializes_processes_and_unlocks_inherited_descriptors() {
    let e = env();
    let reserved = format!("turn-{}", "a".repeat(64));
    let _other = e.trees.lock_clone(&reserved).unwrap();
    assert!(
        !e.trees
            .layout
            .root()
            .join(format!("clones/.locks/{reserved}.lock"))
            .exists()
    );
    let guard = e.trees.lock_clone("demo").unwrap();
    let inherited = guard.0.try_clone().unwrap();
    let path = e.trees.layout.root().join("clones/.locks/demo.lock");
    let child = |expect: bool| {
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "integration::clone_lock_child"])
            .env("HGL_TEST_CLONE_LOCK", &path);
        if expect {
            cmd.env("HGL_TEST_EXPECT_LOCK", "1");
        } else {
            cmd.env_remove("HGL_TEST_EXPECT_LOCK");
        }
        // Captured: the child's own results are not this run's.
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    child(false);
    drop(guard);
    child(true);
    drop(inherited);
}
#[test]
fn salvage_preserves_non_utf8_patch_bytes() {
    let e = env();
    let c = e
        .trees
        .create(&seat("w1"), &task(981), &implement("bytes"))
        .unwrap();
    let src = c.dir.join("src");
    std::fs::write(src.join("raw.txt"), b"committed \xff\n").unwrap();
    e.git.run(&src, ["add", "raw.txt"]).unwrap();
    e.git
        .run(
            &src,
            [
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-m",
                "raw bytes",
            ],
        )
        .unwrap();
    std::fs::write(src.join("raw.txt"), b"modified \xfe\n").unwrap();
    let rm = e
        .trees
        .remove(&seat("w1"), &task(981), false)
        .unwrap()
        .unwrap();
    let patch = std::fs::read(rm.salvage.unwrap()).unwrap();
    assert!(
        patch
            .windows(b"+committed \xff\n".len())
            .any(|w| w == b"+committed \xff\n")
    );
    assert!(
        patch
            .windows(b"+modified \xfe\n".len())
            .any(|w| w == b"+modified \xfe\n")
    );
}

fn assert_invalid_metadata_removed(metadata: &str, create_target: bool) {
    let e = env();
    let dir = e
        .trees
        .layout
        .task_dir(&seat("w1"), &task(982), false)
        .unwrap();
    let src = dir.join("src");
    std::fs::create_dir_all(&src).unwrap();
    if create_target {
        std::fs::create_dir_all(dir.join("metadata")).unwrap();
    }
    std::fs::write(src.join(".git"), metadata).unwrap();
    let removed = e
        .trees
        .remove(&seat("w1"), &task(982), false)
        .unwrap()
        .unwrap();
    assert!(removed.salvage.is_none());
    assert!(!dir.exists());
}

#[test]
fn removal_with_pruned_worktree_metadata() {
    assert_invalid_metadata_removed("gitdir: ../missing\n", false);
}

#[test]
fn removal_with_malformed_worktree_metadata() {
    assert_invalid_metadata_removed("not a gitdir\n", false);
}

#[test]
fn removal_with_worktree_metadata_missing_head() {
    assert_invalid_metadata_removed("gitdir: ../metadata\n", true);
}

/// Two trees of one task: w1's, w2's at the task's branch, after w1 pushed a first commit.
fn two_trees(e: &Env, n: u64) -> (Created, PathBuf, PathBuf, String) {
    let w1 = e
        .trees
        .create(&seat("w1"), &task(n), &implement("Paths"))
        .unwrap();
    let src1 = w1.dir.join("src");
    let branch = w1.file.branch.clone().unwrap();
    commit(&e.git, &src1, "a.txt", "w1\n", "w1's work");
    push(e, &src1, &branch);
    let w2 = e
        .trees
        .create(&seat("w2"), &task(n), &implement("Paths"))
        .unwrap();
    let src2 = w2.dir.join("src");
    (w1, src1, src2, branch)
}

/// w2 commits `path` (making its directories) and pushes.
fn push_file(e: &Env, src2: &Path, branch: &str, path: &str) {
    if let Some(d) = Path::new(path).parent() {
        std::fs::create_dir_all(src2.join(d)).unwrap();
    }
    commit(&e.git, src2, path, "w2\n", "w2 adds");
    push(e, src2, branch);
}

/// r6's findings 3 and 4 on PR 94: an untracked path git would quote, and a file of one side
/// where the other has a directory, either way round, block the refresh before the merge.
/// Disjoint paths under one new directory still fast-forward.
#[test]
fn quoted_paths_and_file_directory_collisions_block_the_refresh() {
    let cases: [(&str, &str, &str); 3] = [
        ("new/é", "new/é", "new/é"),
        ("new/c", "new", "new/c"),
        ("new", "new/c", "new"),
    ];
    for (i, (ours, theirs, blocked)) in cases.into_iter().enumerate() {
        let e = env();
        let (w1, src1, src2, branch) = two_trees(&e, 90 + i as u64);
        let before = head(&e, &src1);
        if let Some(d) = Path::new(ours).parent() {
            std::fs::create_dir_all(src1.join(d)).unwrap();
        }
        std::fs::write(src1.join(ours), "w1's own\n").unwrap();
        push_file(&e, &src2, &branch, theirs);
        match e.trees.refresh_branch(&w1.dir, &w1.file).unwrap() {
            Refresh::Blocked { why, files, .. } => {
                assert!(why.contains("uncommitted"), "{ours} vs {theirs}: {why}");
                assert_eq!(files, [blocked], "{ours} vs {theirs}");
            }
            other => panic!("{ours} vs {theirs}: {other:?}"),
        }
        assert_eq!(
            head(&e, &src1),
            before,
            "{ours} vs {theirs}: left as it was"
        );
        assert_eq!(
            std::fs::read_to_string(src1.join(ours)).unwrap(),
            "w1's own\n"
        );
    }
    let e = env();
    let (w1, src1, src2, branch) = two_trees(&e, 99);
    std::fs::create_dir(src1.join("new")).unwrap();
    std::fs::write(src1.join("new/a"), "w1's own\n").unwrap();
    push_file(&e, &src2, &branch, "new/b");
    let pushed = head(&e, &src2);
    assert_eq!(
        e.trees.refresh_branch(&w1.dir, &w1.file).unwrap(),
        Refresh::Forwarded(pushed)
    );
    assert_eq!(std::fs::read_to_string(src1.join("new/b")).unwrap(), "w2\n");
    assert_eq!(
        std::fs::read_to_string(src1.join("new/a")).unwrap(),
        "w1's own\n"
    );
}

fn trees_ignoring_config(e: &Env) -> (Created, PathBuf, PathBuf, String) {
    let (w1, src1, src2, branch) = two_trees(e, 253);
    let ignored = commit(
        &e.git,
        &src2,
        ".gitignore",
        "config/\n",
        "Ignore config files",
    );
    push(e, &src2, &branch);
    assert_eq!(
        e.trees.refresh_branch(&w1.dir, &w1.file).unwrap(),
        Refresh::Forwarded(ignored)
    );
    (w1, src1, src2, branch)
}

#[test]
fn ignored_files_block_refresh_only_when_they_collide() {
    for pushed_path in ["config/local.ini", "config/default.ini"] {
        let e = env();
        let (w1, src1, src2, branch) = trees_ignoring_config(&e);
        let before = head(&e, &src1);
        let local = src1.join("config/local.ini");
        std::fs::create_dir(src1.join("config")).unwrap();
        std::fs::write(&local, "local overrides\n").unwrap();
        assert_eq!(status(&e, &src1), "", "local config is ignored");

        commit(
            &e.git,
            &src2,
            ".gitignore",
            "",
            "Stop ignoring config files",
        );
        push_file(&e, &src2, &branch, pushed_path);
        let refreshed = e.trees.refresh_branch(&w1.dir, &w1.file).unwrap();
        if pushed_path == "config/local.ini" {
            let Refresh::Blocked { files, .. } = refreshed else {
                panic!("{refreshed:?}");
            };
            assert_eq!(files, ["config/local.ini"]);
            assert_eq!(head(&e, &src1), before);
        } else {
            let pushed = head(&e, &src2);
            assert_eq!(refreshed, Refresh::Forwarded(pushed.clone()));
            assert_eq!(head(&e, &src1), pushed);
            assert_eq!(
                std::fs::read_to_string(src1.join(pushed_path)).unwrap(),
                "w2\n"
            );
        }
        assert_eq!(
            std::fs::read_to_string(&local).unwrap(),
            "local overrides\n"
        );
    }
}

#[test]
fn refresh_bounds_and_escapes_ignored_collision_diagnostics() {
    let e = env();
    let (w1, src1, src2, branch) = trees_ignoring_config(&e);
    let before = head(&e, &src1);
    let config = src1.join("config");
    std::fs::create_dir(&config).unwrap();
    let hostile = config.join("00-\x1b[31m\nnext-line");
    let long = config.join(format!("01-{}", "é".repeat(90)));
    let fake_secret = format!("ghp_{}", "synthetictoken".repeat(2));
    let secret = config.join(format!("02-{fake_secret}"));
    for path in [&hostile, &long, &secret] {
        std::fs::write(path, "local\n").unwrap();
    }
    for n in 0..10_000 {
        std::fs::write(config.join(format!("file-{n:05}")), "local\n").unwrap();
    }

    commit(&e.git, &src2, ".gitignore", "", "Stop ignoring config");
    push_file(&e, &src2, &branch, "config");
    let Refresh::Blocked {
        files,
        omitted_files,
        ..
    } = e.trees.refresh_branch(&w1.dir, &w1.file).unwrap()
    else {
        panic!("expected the ignored directory to block refresh");
    };
    assert_eq!(files.len(), 8);
    assert_eq!(omitted_files, 9_995);
    assert!(files.iter().all(|path| path.len() <= 128));
    assert!(files.iter().all(|path| !path.chars().any(char::is_control)));
    assert_eq!(files[0], r"config/00-\u{1b}[31m\nnext-line");
    assert!(
        files
            .iter()
            .any(|path| path.starts_with("config/01-") && path.ends_with('…'))
    );
    assert_eq!(files[2], "config/02-[redacted]");
    assert_eq!(head(&e, &src1), before);
    assert_eq!(std::fs::read_to_string(hostile).unwrap(), "local\n");
    assert_eq!(
        std::fs::read_to_string(config.join("file-09999")).unwrap(),
        "local\n"
    );
}

#[test]
fn refresh_blocks_a_push_inside_an_ignored_nested_repository() {
    let e = env();
    let (w1, src1, src2, branch) = trees_ignoring_config(&e);
    let nested = src1.join("config/nested");
    std::fs::create_dir_all(&nested).unwrap();
    e.git.run(&nested, ["init", "--quiet"]).unwrap();
    let local = nested.join("local.ini");
    std::fs::write(&local, "local overrides\n").unwrap();

    // Track a sibling while keeping the directory ignored in the kept checkout.
    commit(
        &e.git,
        &src2,
        ".gitignore",
        "config/nested/\n",
        "Ignore nested repo",
    );
    push_file(&e, &src2, &branch, "config/nested-sibling.ini");
    let before = head(&e, &src2);
    assert_eq!(
        e.trees.refresh_branch(&w1.dir, &w1.file).unwrap(),
        Refresh::Forwarded(before.clone())
    );

    commit(&e.git, &src2, ".gitignore", "", "Stop ignoring nested repo");
    push_file(&e, &src2, &branch, "config/nested/local.ini");
    let refresh = e.trees.refresh_branch(&w1.dir, &w1.file);
    let Ok(Refresh::Blocked { files, .. }) = refresh else {
        panic!("expected the nested repository to block refresh: {refresh:?}");
    };
    assert_eq!(files, ["config/nested/"]);
    assert_eq!(head(&e, &src1), before);
    assert_eq!(std::fs::read_to_string(local).unwrap(), "local overrides\n");
}

/// r6's finding 1 on PR 94: a local branch git refuses to delete (its ref locked) fails the
/// removal and keeps the tree's record, so the owed removal deletes it once it can.
#[test]
fn a_refused_branch_deletion_fails_the_removal_and_is_tried_again() {
    let e = env();
    let (_w1, _src1, _src2, branch) = two_trees(&e, 98);
    let own = format!("{branch}@w2");
    let clone = e.root.join("work/clones/demo");
    let ref_lock = clone.join(format!("refs/heads/{own}.lock"));
    std::fs::create_dir_all(ref_lock.parent().unwrap()).unwrap();
    std::fs::write(&ref_lock, "").unwrap();
    let err = e
        .trees
        .remove(&seat("w2"), &task(98), false)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains(&format!("deleting local branch {own}")),
        "{err}"
    );
    let dir = e.root.join("work/w2/demo-98");
    assert!(dir.join(REMOVING_FILE).is_file(), "the record stays");
    assert!(!dir.join(TASK_FILE).exists(), "no longer a tree to reuse");
    assert!(!dir.join("src").exists(), "the worktree went");
    assert!(e.trees.local_heads(&clone).unwrap().contains(&own));
    std::fs::remove_file(&ref_lock).unwrap();
    let rm = e
        .trees
        .remove(&seat("w2"), &task(98), false)
        .unwrap()
        .unwrap();
    assert_eq!(rm.local_branch.as_deref(), Some(own.as_str()));
    assert!(!dir.exists());
    assert!(!e.trees.local_heads(&clone).unwrap().contains(&own));
}

/// r5 on PR 94: after a refused branch deletion the partial tree is not reused; the task's
/// next create makes a usable tree anew once the ref is free.
#[test]
fn a_create_after_a_refused_branch_deletion_makes_the_tree_anew() {
    let e = env();
    let (_w1, src1, _src2, branch) = two_trees(&e, 97);
    let own = format!("{branch}@w2");
    let clone = e.root.join("work/clones/demo");
    let ref_lock = clone.join(format!("refs/heads/{own}.lock"));
    std::fs::create_dir_all(ref_lock.parent().unwrap()).unwrap();
    std::fs::write(&ref_lock, "").unwrap();
    assert!(e.trees.remove(&seat("w2"), &task(97), false).is_err());
    assert!(
        e.trees.remove(&seat("w2"), &task(97), false).is_err(),
        "retried, refused again"
    );
    assert_eq!(
        e.trees.existing(&seat("w2"), &task(97), false),
        None,
        "no tree to reuse"
    );
    // r6 on PR 94: another commit is pushed before the create; the tree is made from it.
    let pushed = commit(&e.git, &src1, "later.txt", "later\n", "w1 later");
    push(&e, &src1, &branch);
    assert!(
        e.trees
            .create(&seat("w2"), &task(97), &implement("Paths"))
            .is_err(),
        "the earlier removal is refused again: nothing made"
    );
    std::fs::remove_file(&ref_lock).unwrap();
    let c = e
        .trees
        .create(&seat("w2"), &task(97), &implement("Paths"))
        .unwrap();
    assert!(!c.reused, "made anew");
    let src = c.dir.join("src");
    assert_eq!(c.file.local(), Some(own.as_str()));
    assert_eq!(
        e.git
            .run(&src, ["branch", "--show-current"])
            .unwrap()
            .trim(),
        own
    );
    assert_eq!(status(&e, &src), "");
    assert_eq!(head(&e, &src), pushed, "made from the pushed head");
    assert!(!c.dir.join(REMOVING_FILE).exists());
    assert_eq!(
        e.trees.refresh_branch(&c.dir, &c.file).unwrap(),
        Refresh::Current
    );
}

/// r6 on PR 94: a removal whose record cannot be set aside stops before the checkout goes:
/// the tree stays whole and is reused once the obstruction is gone.
#[test]
fn a_record_that_cannot_be_set_aside_leaves_the_tree_whole() {
    let e = env();
    let (_w1, _src1, _src2, _branch) = two_trees(&e, 96);
    let dir = e.root.join("work/w2/demo-96");
    let obstruction = dir.join(REMOVING_FILE);
    std::fs::create_dir_all(obstruction.join("x")).unwrap();
    assert!(e.trees.remove(&seat("w2"), &task(96), false).is_err());
    assert!(dir.join(TASK_FILE).is_file());
    assert!(dir.join("src/.git").exists(), "the checkout stays");
    std::fs::remove_dir_all(&obstruction).unwrap();
    let c = e
        .trees
        .create(&seat("w2"), &task(96), &implement("Paths"))
        .unwrap();
    assert!(c.reused);
    assert_eq!(status(&e, &c.dir.join("src")), "");
}

/// r6's finding 1 at 49b55e49: after w2's interrupted removal, w1 commits privately on its
/// divergent branch. w2's tree made anew starts from the task head w2 pushed, not from
/// w1's private commit.
#[test]
fn a_tree_made_after_an_interrupted_removal_starts_from_the_task_head() {
    let e = env();
    let (_w1, src1, src2, branch) = two_trees(&e, 95);
    let pushed = commit(&e.git, &src2, "w2.txt", "w2\n", "w2 pushes");
    push(&e, &src2, &branch);
    let own = format!("{branch}@w2");
    let ref_lock = e
        .root
        .join(format!("work/clones/demo/refs/heads/{own}.lock"));
    std::fs::write(&ref_lock, "").unwrap();
    assert!(e.trees.remove(&seat("w2"), &task(95), false).is_err());
    let private = commit(&e.git, &src1, "w1.txt", "w1 private\n", "w1 private");
    std::fs::remove_file(&ref_lock).unwrap();
    let c = e
        .trees
        .create(&seat("w2"), &task(95), &implement("Paths"))
        .unwrap();
    let src = c.dir.join("src");
    assert_eq!(c.file.local(), Some(own.as_str()));
    assert_eq!(head(&e, &src), pushed, "the task head");
    assert_eq!(head(&e, &src1), private, "w1's own branch untouched");
}

/// r6's finding 2 at 49b55e49: w1's removal is interrupted with the task's branch locked;
/// w2 then takes that branch and pushes. A handoff back to w1 keeps w2's branch and gives
/// w1 a local branch of its own at the task head.
#[test]
fn a_handoff_back_after_an_interrupted_removal_keeps_the_new_owners_branch() {
    let e = env();
    let w1 = e
        .trees
        .create(&seat("w1"), &task(94), &implement("Back"))
        .unwrap();
    let src1 = w1.dir.join("src");
    let branch = w1.file.branch.clone().unwrap();
    commit(&e.git, &src1, "a.txt", "w1\n", "w1's work");
    push(&e, &src1, &branch);
    let ref_lock = e
        .root
        .join(format!("work/clones/demo/refs/heads/{branch}.lock"));
    std::fs::create_dir_all(ref_lock.parent().unwrap()).unwrap();
    std::fs::write(&ref_lock, "").unwrap();
    assert!(e.trees.remove(&seat("w1"), &task(94), false).is_err());
    std::fs::remove_file(&ref_lock).unwrap();
    let w2 = e
        .trees
        .create(&seat("w2"), &task(94), &implement("Back"))
        .unwrap();
    let src2 = w2.dir.join("src");
    assert_eq!(w2.file.local(), Some(branch.as_str()), "w2 took the branch");
    let theirs = commit(&e.git, &src2, "b.txt", "w2\n", "w2's work");
    push(&e, &src2, &branch);
    let back = e
        .trees
        .create(&seat("w1"), &task(94), &implement("Back"))
        .unwrap();
    let own = format!("{branch}@w1");
    assert_eq!(back.file.local(), Some(own.as_str()));
    assert_eq!(head(&e, &back.dir.join("src")), theirs, "the task head");
    assert_eq!(
        e.git
            .run(&src2, ["branch", "--show-current"])
            .unwrap()
            .trim(),
        branch,
        "w2 keeps its branch"
    );
    assert_eq!(head(&e, &src2), theirs);
}

/// r6's finding 3 at 49b55e49: removals tried again while the record cannot be set aside
/// write the unchanged salvage once.
#[test]
fn a_removal_tried_again_writes_unchanged_salvage_once() {
    let e = env();
    let (_w1, _src1, src2, _branch) = two_trees(&e, 93);
    std::fs::write(src2.join("dirty.txt"), "unsaved\n").unwrap();
    let dir = e.root.join("work/w2/demo-93");
    let obstruction = dir.join(REMOVING_FILE);
    std::fs::create_dir_all(obstruction.join("x")).unwrap();
    for _ in 0..3 {
        assert!(e.trees.remove(&seat("w2"), &task(93), false).is_err());
    }
    let patches = || -> Vec<PathBuf> {
        std::fs::read_dir(e.root.join("work/salvage"))
            .unwrap()
            .map(|d| d.unwrap().path())
            .filter(|p| {
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("w2-demo-93-")
            })
            .collect()
    };
    assert_eq!(patches().len(), 1, "{:?}", patches());
    // A change since is saved anew.
    std::fs::write(src2.join("dirty.txt"), "changed\n").unwrap();
    assert!(e.trees.remove(&seat("w2"), &task(93), false).is_err());
    assert_eq!(patches().len(), 2, "{:?}", patches());
    std::fs::remove_dir_all(&obstruction).unwrap();
    let rm = e
        .trees
        .remove(&seat("w2"), &task(93), false)
        .unwrap()
        .unwrap();
    assert_eq!(patches().len(), 2, "the last one reused: {:?}", rm.salvage);
}

/// The salvage patches of `who` (a seat) for task `n`, read.
fn salvaged(e: &Env, who: &str, n: u64) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(e.root.join("work/salvage")) else {
        return Vec::new();
    };
    rd.map(|d| d.unwrap().path())
        .filter(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(&format!("{who}-demo-{n}-"))
                && p.extension().is_some_and(|x| x == "patch")
        })
        .map(|p| String::from_utf8_lossy(&std::fs::read(p).unwrap()).into_owned())
        .collect()
}

fn origin_head(e: &Env, branch: &str) -> String {
    e.git
        .run(
            &e.root.join("demo.git"),
            ["rev-parse", &format!("refs/heads/{branch}")],
        )
        .unwrap()
        .trim()
        .to_string()
}

/// r6's first open case at 1ff27f92: after w1's interrupted removal w2 takes the branch,
/// pushes, then commits privately. The handoff back to w1 fails once on a held ref; the
/// retry still starts at the task head, not at w2's private commit (TREE-START).
#[test]
fn a_retried_handoff_back_starts_at_the_task_head() {
    let e = env();
    let w1 = e
        .trees
        .create(&seat("w1"), &task(89), &implement("Back"))
        .unwrap();
    let src1 = w1.dir.join("src");
    let branch = w1.file.branch.clone().unwrap();
    commit(&e.git, &src1, "a.txt", "w1\n", "w1's work");
    push(&e, &src1, &branch);
    let refs = e.root.join("work/clones/demo/refs/heads");
    let lock = |name: &str| {
        let l = refs.join(format!("{name}.lock"));
        std::fs::create_dir_all(l.parent().unwrap()).unwrap();
        std::fs::write(&l, "").unwrap();
        l
    };
    let held = lock(&branch);
    assert!(e.trees.remove(&seat("w1"), &task(89), false).is_err());
    std::fs::remove_file(&held).unwrap();
    let w2 = e
        .trees
        .create(&seat("w2"), &task(89), &implement("Back"))
        .unwrap();
    let src2 = w2.dir.join("src");
    assert_eq!(w2.file.local(), Some(branch.as_str()));
    let pushed = commit(&e.git, &src2, "b.txt", "w2\n", "w2 pushes");
    push(&e, &src2, &branch);
    let private = commit(&e.git, &src2, "c.txt", "w2 private\n", "w2 private");
    let own = format!("{branch}@w1");
    let held = lock(&own);
    assert!(
        e.trees
            .create(&seat("w1"), &task(89), &implement("Back"))
            .is_err(),
        "the held ref fails the create"
    );
    assert_eq!(e.trees.existing(&seat("w1"), &task(89), false), None);
    std::fs::remove_file(&held).unwrap();
    let back = e
        .trees
        .create(&seat("w1"), &task(89), &implement("Back"))
        .unwrap();
    assert_eq!(back.file.local(), Some(own.as_str()));
    assert_eq!(head(&e, &back.dir.join("src")), pushed, "the task head");
    assert_eq!(
        head(&e, &src2),
        private,
        "w2's private commit stays in w2's tree"
    );
    assert_eq!(
        e.trees.refresh_branch(&back.dir, &back.file).unwrap(),
        Refresh::Current
    );
}

/// r6's second open case at 1ff27f92: after w2 pushed and its removal was interrupted, w1
/// commits privately and detaches HEAD. w1's tree still names the task's branch, so w2 is
/// made on a branch of its own at the task head; w1's commit stays, and w1's next turn is
/// blocked until its HEAD is back on its branch.
#[test]
fn a_detached_tree_keeps_its_branch_and_is_blocked() {
    let e = env();
    let (w1, src1, src2, branch) = two_trees(&e, 88);
    let pushed = commit(&e.git, &src2, "w2.txt", "w2\n", "w2 pushes");
    push(&e, &src2, &branch);
    let own = format!("{branch}@w2");
    let held = e
        .root
        .join(format!("work/clones/demo/refs/heads/{own}.lock"));
    std::fs::write(&held, "").unwrap();
    assert!(e.trees.remove(&seat("w2"), &task(88), false).is_err());
    std::fs::remove_file(&held).unwrap();
    let private = commit(&e.git, &src1, "w1.txt", "w1 private\n", "w1 private");
    e.git
        .run(&src1, ["checkout", "--quiet", "--detach"])
        .unwrap();
    let w2 = e
        .trees
        .create(&seat("w2"), &task(88), &implement("Paths"))
        .unwrap();
    assert_eq!(w2.file.local(), Some(own.as_str()), "the branch is w1's");
    assert_eq!(head(&e, &w2.dir.join("src")), pushed, "the task head");
    let clone = e.root.join("work/clones/demo");
    assert_eq!(
        e.git
            .run(&clone, ["rev-parse", &format!("refs/heads/{branch}")])
            .unwrap()
            .trim(),
        private,
        "w1's branch untouched"
    );
    match e.trees.refresh_branch(&w1.dir, &w1.file).unwrap() {
        Refresh::Blocked { why, files, .. } => {
            assert!(why.contains("detached"), "{why}");
            assert!(files.is_empty());
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(head(&e, &src1), private, "left as it was");
    // Back on its branch: the check passes, and the refresh finds w1's private commit
    // diverged from what w2 pushed.
    e.git.run(&src1, ["checkout", "--quiet", &branch]).unwrap();
    match e.trees.refresh_branch(&w1.dir, &w1.file).unwrap() {
        Refresh::Blocked { why, .. } => assert!(why.contains("diverged"), "{why}"),
        other => panic!("{other:?}"),
    }
}

/// Item 4 of the TREE-START design: a kept tree whose HEAD is on another branch is blocked.
#[test]
fn a_tree_on_another_branch_is_blocked() {
    let e = env();
    let c = e
        .trees
        .create(&seat("w1"), &task(87), &implement("Other"))
        .unwrap();
    let src = c.dir.join("src");
    e.git
        .run(&src, ["checkout", "--quiet", "-b", "elsewhere"])
        .unwrap();
    match e.trees.refresh_branch(&c.dir, &c.file).unwrap() {
        Refresh::Blocked { why, .. } => assert!(why.contains("elsewhere"), "{why}"),
        other => panic!("{other:?}"),
    }
}

/// TREE-START (hgl-ai#89), per pre-state of the clone: a new tree's HEAD is the task head on
/// origin, and every commit that was only local is in salvage or still in its live tree.
#[test]
fn a_new_tree_starts_at_the_task_head_whatever_the_clone_holds() {
    #[derive(Debug, Clone, Copy)]
    enum Pre {
        /// A leftover `<branch>`, no tree: ahead, behind, diverged.
        Leftover(Tip),
        /// A leftover `<branch>@w2` while w3's live tree has `<branch>`.
        LeftoverOwn(Tip),
        /// w3's tree has `<branch>`, with a private commit, attached or detached.
        Live { detached: bool },
        /// A leftover `<branch>` ahead, its ref held on the first try.
        HeldOnce,
    }
    #[derive(Debug, Clone, Copy)]
    enum Tip {
        Ahead,
        Behind,
        Diverged,
    }
    let cases = [
        Pre::Leftover(Tip::Ahead),
        Pre::Leftover(Tip::Behind),
        Pre::Leftover(Tip::Diverged),
        Pre::LeftoverOwn(Tip::Ahead),
        Pre::LeftoverOwn(Tip::Behind),
        Pre::LeftoverOwn(Tip::Diverged),
        Pre::Live { detached: false },
        Pre::Live { detached: true },
        Pre::HeldOnce,
    ];
    for (i, pre) in cases.into_iter().enumerate() {
        let n = 60 + i as u64;
        let e = env();
        let clone = e.root.join("work/clones/demo");
        // w1 pushes P; L (on P) and D (on main) are commits only this clone has.
        let w1 = e
            .trees
            .create(&seat("w1"), &task(n), &implement("Pre"))
            .unwrap();
        let src1 = w1.dir.join("src");
        let branch = w1.file.branch.clone().unwrap();
        let base = head(&e, &src1);
        let p = commit(&e.git, &src1, "p.txt", "p\n", "pushed P");
        push(&e, &src1, &branch);
        let l = commit(&e.git, &src1, "l.txt", "l\n", "local L");
        e.git
            .run(&src1, ["checkout", "--quiet", "--detach", &base])
            .unwrap();
        let d = commit(&e.git, &src1, "d.txt", "d\n", "local D");
        e.git.run(&src1, ["checkout", "--quiet", &branch]).unwrap();
        e.git
            .run(&src1, ["reset", "--quiet", "--hard", &p])
            .unwrap();
        e.trees.remove(&seat("w1"), &task(n), false).unwrap();
        let tip = |t: Tip| match t {
            Tip::Ahead => (l.clone(), Some("local L")),
            Tip::Behind => (base.clone(), None),
            Tip::Diverged => (d.clone(), Some("local D")),
        };
        let set = |name: &str, at: &str| {
            e.git
                .run(&clone, ["branch", "--force", "--no-track", name, at])
                .unwrap();
        };
        let mut want_ref = branch.clone();
        let mut only_local: Option<&str> = None;
        let mut live = None;
        let mut held = None;
        match pre {
            Pre::Leftover(t) => {
                let (at, subject) = tip(t);
                set(&branch, &at);
                only_local = subject;
            }
            Pre::LeftoverOwn(t) => {
                let w3 = e
                    .trees
                    .create(&seat("w3"), &task(n), &implement("Pre"))
                    .unwrap();
                live = Some((w3.dir.join("src"), head(&e, &w3.dir.join("src"))));
                let (at, subject) = tip(t);
                want_ref = format!("{branch}@w2");
                set(&want_ref, &at);
                only_local = subject;
            }
            Pre::Live { detached } => {
                let w3 = e
                    .trees
                    .create(&seat("w3"), &task(n), &implement("Pre"))
                    .unwrap();
                let src3 = w3.dir.join("src");
                let mine = commit(&e.git, &src3, "w3.txt", "w3\n", "w3 private");
                if detached {
                    e.git
                        .run(&src3, ["checkout", "--quiet", "--detach"])
                        .unwrap();
                }
                live = Some((src3, mine));
                want_ref = format!("{branch}@w2");
            }
            Pre::HeldOnce => {
                set(&branch, &l);
                only_local = Some("local L");
                let lock = clone.join(format!("refs/heads/{branch}.lock"));
                std::fs::write(&lock, "").unwrap();
                held = Some(lock);
            }
        }
        if let Some(lock) = &held {
            assert!(
                e.trees
                    .create(&seat("w2"), &task(n), &implement("Pre"))
                    .is_err(),
                "{pre:?}: the held ref fails the create"
            );
            assert_eq!(e.trees.existing(&seat("w2"), &task(n), false), None);
            std::fs::remove_file(lock).unwrap();
        }
        let c = e
            .trees
            .create(&seat("w2"), &task(n), &implement("Pre"))
            .unwrap();
        let src = c.dir.join("src");
        assert_eq!(head(&e, &src), origin_head(&e, &branch), "{pre:?}");
        assert_eq!(head(&e, &src), p, "{pre:?}");
        assert_eq!(c.file.local(), Some(want_ref.as_str()), "{pre:?}");
        assert_eq!(
            e.git
                .run(&src, ["branch", "--show-current"])
                .unwrap()
                .trim(),
            want_ref,
            "{pre:?}"
        );
        assert_eq!(
            e.trees.refresh_branch(&c.dir, &c.file).unwrap(),
            Refresh::Current,
            "{pre:?}"
        );
        let patches = salvaged(&e, "w2", n);
        match only_local {
            Some(subject) => {
                assert_eq!(patches.len(), 1, "{pre:?}: salvaged once");
                assert!(patches[0].contains(subject), "{pre:?}: {}", patches[0]);
            }
            None => assert!(patches.is_empty(), "{pre:?}: nothing only local"),
        }
        if let Some((src3, at)) = live {
            assert_eq!(head(&e, &src3), at, "{pre:?}: the live tree untouched");
        }
    }
}

/// A leftover local branch `name` at the tip of `src`'s tree, no tree left: the tree's
/// directory goes by hand, as an interrupted removal would leave it.
fn leave_branch(e: &Env, dir: &Path) {
    std::fs::remove_dir_all(dir).unwrap();
    e.git
        .run(&e.root.join("work/clones/demo"), ["worktree", "prune"])
        .unwrap();
}

/// The heads a salvage bundle holds, after `git bundle verify`.
fn bundle_heads(e: &Env, patch: &Path) -> String {
    let b = patch.with_extension("bundle");
    let clone = e.root.join("work/clones/demo");
    e.git
        .run(&clone, ["bundle", "verify", "--quiet", b.to_str().unwrap()])
        .unwrap();
    e.git
        .run(&clone, ["bundle", "list-heads", b.to_str().unwrap()])
        .unwrap()
}

fn salvage_patches(e: &Env, who: &str, n: u64) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(e.root.join("work/salvage")) else {
        return Vec::new();
    };
    rd.map(|d| d.unwrap().path())
        .filter(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(&format!("{who}-demo-{n}-"))
                && p.extension().is_some_and(|x| x == "patch")
        })
        .collect()
}

#[test]
fn a_failed_branch_listing_or_fetch_fails_the_check_before_a_turn() {
    let e = env();
    let (w1, src1, src2, branch) = two_trees(&e, 89);
    let before = head(&e, &src1);
    let theirs = commit(&e.git, &src2, "w2.txt", "w2\n", "w2 pushes");
    push(&e, &src2, &branch);
    let (trees, marker) = faulty_trees(&e);
    // The clone's general fetch works; the listing or the task branch's own fetch fails.
    let refspec = format!("+refs/heads/{branch}:refs/remotes/origin/{branch}");
    for arg in ["ls-remote", &refspec] {
        std::fs::write(&marker, arg).unwrap();
        let err = trees.refresh_branch(&w1.dir, &w1.file).unwrap_err();
        assert!(
            matches!(
                err,
                TreeError::Git {
                    code: Some(128),
                    ..
                }
            ),
            "{err}"
        );
        assert_eq!(head(&e, &src1), before);
    }
    std::fs::remove_file(&marker).unwrap();
    assert_eq!(
        trees.refresh_branch(&w1.dir, &w1.file).unwrap(),
        Refresh::Forwarded(theirs)
    );
    // A branch origin does not have is its word for it, not a failure.
    let w3 = e
        .trees
        .create(&seat("w3"), &task(88), &implement("Never pushed"))
        .unwrap();
    assert_eq!(
        trees.refresh_branch(&w3.dir, &w3.file).unwrap(),
        Refresh::Current
    );
}

#[test]
fn refresh_matches_the_exact_published_branch() {
    let e = env();
    let c = e
        .trees
        .create(&seat("w1"), &task(263), &implement("Exact branch"))
        .unwrap();
    let src = c.dir.join("src");
    let branch = c.file.branch.as_deref().unwrap();
    let tag = format!("archive/refs/heads/{branch}");
    let tag_ref = format!("refs/tags/{tag}");
    e.git.run(&e.seed, ["tag", &tag]).unwrap();
    e.git
        .run(&e.seed, ["push", "--quiet", "origin", &tag_ref])
        .unwrap();
    assert_eq!(
        e.trees.refresh_branch(&c.dir, &c.file).unwrap(),
        Refresh::Current
    );
    assert_eq!(head(&e, &src), c.file.start);
    assert!(status(&e, &src).is_empty());

    let pushed = commit(&e.git, &e.seed, "pushed.txt", "new\n", "advance task");
    push(&e, &e.seed, branch);
    assert_eq!(
        e.trees.refresh_branch(&c.dir, &c.file).unwrap(),
        Refresh::Forwarded(pushed.clone())
    );
    assert_eq!(head(&e, &src), pushed);
    assert_eq!(
        std::fs::read_to_string(src.join("pushed.txt")).unwrap(),
        "new\n"
    );
}

/// r6's finding 2 at 91021b61: w1 commits on its branch, then detaches at the published
/// parent; w2 takes `<branch>@w2`. Removing w1 deletes w1's branch, and its private commit
/// is in the salvage.
#[test]
fn removing_a_detached_tree_salvages_its_branch() {
    let e = env();
    let w1 = e
        .trees
        .create(&seat("w1"), &task(87), &implement("Detached"))
        .unwrap();
    let src1 = w1.dir.join("src");
    let branch = w1.file.branch.clone().unwrap();
    commit(&e.git, &src1, "a.txt", "a\n", "published");
    push(&e, &src1, &branch);
    let private = commit(&e.git, &src1, "p.txt", "p\n", "w1 private");
    e.git
        .run(&src1, ["checkout", "--quiet", "--detach", "HEAD~"])
        .unwrap();
    let w2 = e
        .trees
        .create(&seat("w2"), &task(87), &implement("Detached"))
        .unwrap();
    assert_eq!(w2.file.local(), Some(format!("{branch}@w2").as_str()));
    let rm = e
        .trees
        .remove(&seat("w1"), &task(87), false)
        .unwrap()
        .unwrap();
    assert_eq!(rm.local_branch.as_deref(), Some(branch.as_str()));
    let patch = rm.salvage.expect("salvaged");
    let text = std::fs::read_to_string(&patch).unwrap();
    assert!(text.contains("w1 private"), "{text}");
    assert!(bundle_heads(&e, &patch).contains(&private));
}

/// A shared clone whose `core.bare` holds a path rather than a boolean (hgl-ai#1078) is
/// refused before any tree is made from it.
#[test]
fn a_clone_whose_core_bare_is_not_a_boolean_is_refused() {
    let e = env();
    e.trees
        .create(&seat("w1"), &task(1078), &implement("First"))
        .unwrap();
    let clone = e.root.join("work/clones/demo");
    let worktree = e.root.join("work/some/worktree");
    e.git
        .run(&clone, ["config", "core.bare", worktree.to_str().unwrap()])
        .unwrap();
    match e
        .trees
        .create(&seat("w2"), &task(1079), &implement("Second"))
    {
        Err(TreeError::Invalid(m)) => assert!(m.contains("not a bare repository"), "{m}"),
        other => panic!("{other:?}"),
    }
}

fn fresh_clone(e: &Env) -> PathBuf {
    let fresh = e.root.join("fresh");
    let origin = e.root.join("demo.git");
    e.git
        .run(
            &e.root,
            [
                "clone",
                "--quiet",
                "--no-local",
                origin.to_str().unwrap(),
                fresh.to_str().unwrap(),
            ],
        )
        .unwrap();
    fresh
}

#[test]
fn an_uncommitted_patch_records_its_published_checkout_base() {
    let e = env();
    let c = e
        .trees
        .create(&seat("w1"), &task(262), &implement("Published patch base"))
        .unwrap();
    let src = c.dir.join("src");
    let branch = c.file.branch.as_deref().unwrap();
    let parent = commit(&e.git, &src, "edit.txt", "parent\n", "published parent");
    commit(&e.git, &src, "edit.txt", "tip\n", "published tip");
    push(&e, &src, branch);
    e.trees.refresh_branch(&c.dir, &c.file).unwrap();
    e.git
        .run(&src, ["switch", "--quiet", "--detach", &parent])
        .unwrap();
    std::fs::write(src.join("edit.txt"), "recovered\n").unwrap();

    let patch = e
        .trees
        .remove(&seat("w1"), &task(262), false)
        .unwrap()
        .unwrap()
        .salvage
        .unwrap();
    let text = std::fs::read_to_string(&patch).unwrap();
    assert!(text.contains("unpushed commits: 0"), "{text}");
    assert!(!patch.with_extension("bundle").exists());
    let checkout = text
        .lines()
        .find_map(|line| line.strip_prefix("# checkout: "))
        .expect("full checkout base in patch header");
    assert_eq!(checkout, parent);
    let fresh = fresh_clone(&e);
    e.git
        .run(&fresh, ["switch", "--quiet", "--detach", checkout])
        .unwrap();
    e.git
        .run(&fresh, ["apply", patch.to_str().unwrap()])
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(fresh.join("edit.txt")).unwrap(),
        "recovered\n"
    );
}

#[test]
fn removing_a_clean_unborn_checkout_salvages_the_recorded_branch() {
    let e = env();
    let c = e
        .trees
        .create(&seat("w1"), &task(265), &implement("Unborn checkout"))
        .unwrap();
    let src = c.dir.join("src");
    let branch = c.file.local().unwrap();
    let private = commit(&e.git, &src, "private.txt", "private\n", "private commit");
    e.git
        .run(&src, ["switch", "--quiet", "--orphan", "new-history"])
        .unwrap();
    assert!(status(&e, &src).is_empty());

    let removed = e
        .trees
        .remove(&seat("w1"), &task(265), false)
        .unwrap()
        .unwrap();
    assert_eq!(removed.local_branch.as_deref(), Some(branch));
    assert!(!c.dir.exists());
    let bundle = removed.salvage.unwrap().with_extension("bundle");
    let fresh = fresh_clone(&e);
    e.git
        .run(
            &fresh,
            [
                "fetch",
                "--quiet",
                bundle.to_str().unwrap(),
                &format!("refs/heads/{branch}:refs/restored"),
            ],
        )
        .unwrap();
    assert_eq!(
        e.git
            .run(&fresh, ["rev-parse", "refs/restored"])
            .unwrap()
            .trim(),
        private
    );
    assert!(
        e.trees
            .remove(&seat("w1"), &task(265), false)
            .unwrap()
            .is_none()
    );
    assert_eq!(salvage_patches(&e, "w1", 265).len(), 1);
}

#[test]
fn failing_to_resolve_an_existing_checkout_tip_holds_cleanup() {
    let e = env();
    let c = e
        .trees
        .create(&seat("w1"), &task(265), &implement("Existing checkout tip"))
        .unwrap();
    let src = c.dir.join("src");
    let branch = c.file.local().unwrap();
    let private = commit(&e.git, &src, "private.txt", "private\n", "private commit");
    e.git
        .run(&src, ["switch", "--quiet", "-c", "checkout-tip"])
        .unwrap();
    let (trees, marker) = faulty_trees(&e);
    for arg in [
        "symbolic-ref",
        "refs/heads/checkout-tip",
        "refs/heads/checkout-tip^{commit}",
        "status",
    ] {
        std::fs::write(&marker, arg).unwrap();
        let err = trees.remove(&seat("w1"), &task(265), false).unwrap_err();
        assert!(
            matches!(
                err,
                TreeError::Git {
                    code: Some(128),
                    ..
                }
            ),
            "{err}"
        );
        assert!(c.dir.join(TASK_FILE).is_file());
        assert_eq!(head(&e, &src), private);
        assert_eq!(
            e.git
                .run(&src, ["rev-parse", &format!("refs/heads/{branch}")])
                .unwrap()
                .trim(),
            private
        );
        assert!(salvage_patches(&e, "w1", 265).is_empty());
    }
    std::fs::remove_file(marker).unwrap();
    let patch = trees
        .remove(&seat("w1"), &task(265), false)
        .unwrap()
        .unwrap()
        .salvage
        .unwrap();
    assert!(bundle_heads(&e, &patch).contains(&private));
}

// APFS rejects the byte sequence before Git can create the ref.
#[cfg(target_os = "linux")]
#[test]
fn removing_a_checkout_on_a_non_utf8_branch_salvages_its_tip() {
    let e = env();
    let c = e
        .trees
        .create(&seat("w1"), &task(265), &implement("Checkout ref bytes"))
        .unwrap();
    let src = c.dir.join("src");
    e.git
        .run(
            &src,
            [
                OsStr::new("switch"),
                OsStr::new("-c"),
                OsStr::from_bytes(b"checkout-\xff"),
            ],
        )
        .unwrap();
    let private = commit(
        &e.git,
        &src,
        "private.txt",
        "private\n",
        "checkout-only commit",
    );
    let patch = e
        .trees
        .remove(&seat("w1"), &task(265), false)
        .unwrap()
        .unwrap()
        .salvage
        .unwrap();
    assert!(bundle_heads(&e, &patch).contains(&format!("{private} HEAD")));
}

/// r6's finding 3 at 91021b61: a tag shares the name of a leftover branch one commit ahead
/// of origin. The create salvages the branch's commit before it sets the branch anew.
#[test]
fn a_same_named_tag_does_not_hide_a_leftover_branch() {
    let e = env();
    let w1 = e
        .trees
        .create(&seat("w1"), &task(86), &implement("Tagged"))
        .unwrap();
    let src1 = w1.dir.join("src");
    let branch = w1.file.branch.clone().unwrap();
    let published = commit(&e.git, &src1, "a.txt", "a\n", "published");
    push(&e, &src1, &branch);
    let private = commit(&e.git, &src1, "p.txt", "p\n", "leftover private");
    leave_branch(&e, &w1.dir);
    let clone = e.root.join("work/clones/demo");
    e.git.run(&clone, ["tag", &branch, &published]).unwrap();
    let c = e
        .trees
        .create(&seat("w2"), &task(86), &implement("Tagged"))
        .unwrap();
    assert_eq!(c.file.local(), Some(branch.as_str()));
    assert_eq!(head(&e, &c.dir.join("src")), published);
    let patches = salvage_patches(&e, "w2", 86);
    assert_eq!(patches.len(), 1, "{patches:?}");
    let text = std::fs::read_to_string(&patches[0]).unwrap();
    assert!(text.contains("leftover private"), "{text}");
    assert!(bundle_heads(&e, &patches[0]).contains(&private));
}

/// r6's finding 4 at 91021b61 (and the bot's): a leftover branch whose only local commit
/// is a merge of two published parents. The salvage keeps the merge whole, in its bundle.
#[test]
fn a_leftover_merge_is_salvaged_whole() {
    let e = env();
    let w1 = e
        .trees
        .create(&seat("w1"), &task(85), &implement("Merge"))
        .unwrap();
    let src1 = w1.dir.join("src");
    let branch = w1.file.branch.clone().unwrap();
    commit(&e.git, &src1, "a.txt", "a\n", "published");
    push(&e, &src1, &branch);
    e.git
        .run(&e.seed, ["checkout", "--quiet", "-b", "side", "main"])
        .unwrap();
    commit(&e.git, &e.seed, "s.txt", "s\n", "side");
    e.git
        .run(&e.seed, ["push", "--quiet", "origin", "side"])
        .unwrap();
    e.git.run(&src1, ["fetch", "--quiet", "origin"]).unwrap();
    e.git
        .run(
            &src1,
            [
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "merge",
                "--quiet",
                "--no-ff",
                "-m",
                "the resolution",
                "origin/side",
            ],
        )
        .unwrap();
    let merge = head(&e, &src1);
    leave_branch(&e, &w1.dir);
    let c = e
        .trees
        .create(&seat("w2"), &task(85), &implement("Merge"))
        .unwrap();
    assert_ne!(head(&e, &c.dir.join("src")), merge, "set anew");
    let patches = salvage_patches(&e, "w2", 85);
    assert_eq!(patches.len(), 1, "{patches:?}");
    let text = std::fs::read_to_string(&patches[0]).unwrap();
    assert!(text.contains("unpushed commits: 1"), "{text}");
    assert!(bundle_heads(&e, &patches[0]).contains(&merge));
    // The merge comes back whole from the bundle.
    let clone = e.root.join("work/clones/demo");
    let b = patches[0].with_extension("bundle");
    e.git
        .run(
            &clone,
            [
                "fetch",
                "--quiet",
                b.to_str().unwrap(),
                &format!("refs/heads/{branch}:refs/restored"),
            ],
        )
        .unwrap();
    assert_eq!(
        e.git
            .run(&clone, ["rev-parse", "refs/restored"])
            .unwrap()
            .trim(),
        merge
    );
}

/// A `Trees` whose git fails (exit 128) any command with an argument equal to the text of
/// the returned marker file, while that file exists.
fn faulty_trees(e: &Env) -> (Trees, PathBuf) {
    let marker = e.root.join("fail-arg");
    // Embedded: a tester has no checkout. A child writes it, since a fork by another test
    // can inherit this process's writable descriptor and make exec fail with ETXTBSY on Linux.
    let wrapper = e.root.join("git-faulty");
    let made = std::process::Command::new("/bin/sh")
        .args(["-c", r#"printf %s "$1" >"$2" && chmod 700 "$2""#, "sh"])
        .arg(include_str!("../test-fixtures/git-faulty"))
        .arg(&wrapper)
        .status()
        .unwrap();
    assert!(made.success());
    let mut env = e.git.env.clone();
    env.push(("HGL_TEST_FAIL_ARG".into(), marker.as_os_str().to_owned()));
    let remote = Remote {
        clone_url: format!("{}/{{repo}}.git", e.root.display()),
        branch_prefix: "codex/".into(),
    };
    let trees = Trees::with(
        Layout::new(e.root.join("work")).unwrap(),
        "build-1",
        &remote,
        Git {
            program: wrapper,
            env,
            script: None,
        },
    );
    (trees, marker)
}

/// Git, or a wrapper of it, can say more on stderr than a pipe holds before it answers.
#[test]
fn a_talkative_git_does_not_stop_a_locked_removal() {
    let e = env();
    let (trees, _) = faulty_trees(&e);
    let made = e
        .trees
        .create(&seat("w1"), &task(84), &implement("Talk"))
        .unwrap();
    let src = made.dir.join("src");
    let head = e.git.run(&src, ["rev-parse", "HEAD"]).unwrap();
    let head = head.trim();
    let wrapper = e.root.join("git-faulty");
    let script = "#!/bin/sh\nhead -c 300000 /dev/zero | tr '\\0' x >&2\nexec git \"$@\"\n";
    // Written by another process, as in `faulty_trees`: this one never has it open to write.
    let written = std::process::Command::new("sh")
        .args(["-c", r#"printf %s "$1" >"$2""#, "sh", script])
        .arg(&wrapper)
        .status()
        .unwrap();
    assert!(written.success());
    let clone = e.root.join("work/clones/demo");
    let name = "refs/hgl-ai/probe";
    let exists = || e.git.check(&clone, ["show-ref", "--exists", name]).unwrap();
    e.git.run(&clone, ["update-ref", name, head]).unwrap();
    let delete = |held: Result<()>| {
        trees
            .git
            .delete_ref_holding(&clone, name, head, || held)
            .is_ok()
    };
    assert!(!delete(Err(TreeError::Invalid("stop".into()))));
    assert!(exists(), "an error while the lock is held keeps the ref");
    assert!(delete(Ok(())));
    assert!(!exists());
}

/// r6's finding 1 at ba5640e0: whichever ref read fails (exit 128), a create never resets
/// a leftover branch's private commit unsalvaged. It fails, leaving the branch as it was,
/// or it salvages first; once git works again the commit is salvaged.
#[test]
fn a_failed_ref_read_never_resets_a_branch_unsalvaged() {
    for sub in ["for-each-ref", "show-ref", "rev-parse", "rev-list"] {
        let e = env();
        let w1 = e
            .trees
            .create(&seat("w1"), &task(84), &implement("Faulty"))
            .unwrap();
        let src1 = w1.dir.join("src");
        let branch = w1.file.branch.clone().unwrap();
        let published = commit(&e.git, &src1, "a.txt", "a\n", "published");
        push(&e, &src1, &branch);
        let private = commit(&e.git, &src1, "p.txt", "p\n", "leftover private");
        leave_branch(&e, &w1.dir);
        let clone = e.root.join("work/clones/demo");
        let tip = || {
            e.git
                .run(&clone, ["rev-parse", &format!("refs/heads/{branch}")])
                .unwrap()
                .trim()
                .to_string()
        };
        let (faulty, marker) = faulty_trees(&e);
        std::fs::write(&marker, sub).unwrap();
        let made = faulty.create(&seat("w2"), &task(84), &implement("Faulty"));
        std::fs::remove_file(&marker).unwrap();
        let saved = |e: &Env| {
            salvage_patches(e, "w2", 84).iter().any(|p| {
                std::fs::read_to_string(p)
                    .unwrap()
                    .contains("leftover private")
            })
        };
        match made {
            Err(_) => {
                assert_eq!(tip(), private, "{sub}: left as it was");
                let c = e
                    .trees
                    .create(&seat("w2"), &task(84), &implement("Faulty"))
                    .unwrap();
                assert_eq!(head(&e, &c.dir.join("src")), published, "{sub}");
            }
            Ok(c) => assert_eq!(head(&e, &c.dir.join("src")), published, "{sub}"),
        }
        assert!(saved(&e), "{sub}: the private commit is salvaged");
    }
}

/// r6's finding 2 at ba5640e0: a commit on top of a review tree's own (unpublished) merge.
/// Its bundle holds the merge too, so a clone of origin alone can read it.
#[test]
fn a_review_trees_bundle_needs_only_origin() {
    let e = env();
    e.git
        .run(&e.seed, ["checkout", "--quiet", "-b", "feature"])
        .unwrap();
    let head_ = commit(&e.git, &e.seed, "feature.txt", "f\n", "feature");
    e.git
        .run(&e.seed, ["push", "--quiet", "origin", "feature"])
        .unwrap();
    e.git.run(&e.seed, ["checkout", "--quiet", "main"]).unwrap();
    commit(&e.git, &e.seed, "main.txt", "m\n", "main moves");
    e.git
        .run(&e.seed, ["push", "--quiet", "origin", "main"])
        .unwrap();
    let c = e
        .trees
        .create(
            &seat("r1"),
            &task(83),
            &Create::Review {
                head: head_,
                base: None,
                stamp: None,
            },
        )
        .unwrap();
    let mine = commit(
        &e.git,
        &c.dir.join("src"),
        "r.txt",
        "r\n",
        "on the review merge",
    );
    let rm = e
        .trees
        .remove(&seat("r1"), &task(83), true)
        .unwrap()
        .unwrap();
    let patch = rm.salvage.expect("salvaged");
    let bundle = patch.with_extension("bundle");
    let fresh = e.root.join("fresh.git");
    e.git
        .run(
            &e.root,
            [
                "clone",
                "--quiet",
                "--bare",
                e.root.join("demo.git").to_str().unwrap(),
                fresh.to_str().unwrap(),
            ],
        )
        .unwrap();
    e.git
        .run(
            &fresh,
            ["bundle", "verify", "--quiet", bundle.to_str().unwrap()],
        )
        .unwrap();
    e.git
        .run(
            &fresh,
            [
                "fetch",
                "--quiet",
                bundle.to_str().unwrap(),
                "HEAD:refs/restored",
            ],
        )
        .unwrap();
    assert_eq!(
        e.git
            .run(&fresh, ["rev-parse", "refs/restored"])
            .unwrap()
            .trim(),
        mine
    );
}

/// r6 at 227824c5: the loose-ref directory of a leftover branch with a private commit can
/// be searched but not listed (0300: a listing comes back empty and successful), or not even
/// searched (0200: a lookup is denied). Never read as absent: the create salvages before it
/// resets, or fails with the branch as it was; readable again, the commit is salvaged.
#[test]
fn an_unreadable_ref_directory_never_reads_as_absent() {
    use std::os::unix::fs::PermissionsExt;
    for m in [0o300, 0o200] {
        let e = env();
        let w1 = e
            .trees
            .create(&seat("w1"), &task(82), &implement("Unlistable"))
            .unwrap();
        let src1 = w1.dir.join("src");
        let branch = w1.file.branch.clone().unwrap();
        let published = commit(&e.git, &src1, "a.txt", "a\n", "published");
        push(&e, &src1, &branch);
        let private = commit(&e.git, &src1, "p.txt", "p\n", "leftover private");
        leave_branch(&e, &w1.dir);
        let clone = e.root.join("work/clones/demo");
        let loose = clone.join(format!("refs/heads/{branch}"));
        assert!(loose.is_file(), "a loose ref");
        let dir = loose.parent().unwrap().to_path_buf();
        let mode = |m: u32| std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(m));
        mode(m).unwrap();
        let made = e
            .trees
            .create(&seat("w2"), &task(82), &implement("Unlistable"));
        mode(0o755).unwrap();
        let c = match made {
            Ok(c) => c,
            Err(_) => {
                assert_eq!(
                    e.git
                        .run(&clone, ["rev-parse", &format!("refs/heads/{branch}")])
                        .unwrap()
                        .trim(),
                    private,
                    "{m:o}: left as it was"
                );
                e.trees
                    .create(&seat("w2"), &task(82), &implement("Unlistable"))
                    .unwrap()
            }
        };
        assert_eq!(head(&e, &c.dir.join("src")), published, "{m:o}");
        let patches = salvage_patches(&e, "w2", 82);
        assert_eq!(patches.len(), 1, "{m:o}: {patches:?}");
        assert!(bundle_heads(&e, &patches[0]).contains(&private), "{m:o}");
    }
}

#[test]
fn merged_branch_is_skipped_even_when_it_matches_the_new_title() {
    let e = env();
    let old = "codex/q328-same-title";
    e.git.run(&e.seed, ["checkout", "-b", old]).unwrap();
    let old_head = commit(&e.git, &e.seed, "old", "old", "old");
    e.git.run(&e.seed, ["push", "origin", old]).unwrap();
    let made = e
        .trees
        .create_with_candidates(
            &seat("w1"),
            &task(328),
            &implement("Same title"),
            (Some(42), 1),
            &|| Some("Same title".into()),
            &|branch| Ok(branch != old),
        )
        .unwrap();
    assert_eq!(made.file.branch.as_deref(), Some("codex/q328-same-title-2"));
    assert_eq!(made.file.notes_stream, Some(42));
    assert_ne!(made.file.start, old_head);
}

#[test]
fn failed_merged_lookup_refuses_assignment() {
    let e = env();
    let result = e.trees.create_with_candidates(
        &seat("w1"),
        &task(328),
        &implement("Task"),
        (Some(42), 1),
        &|| None,
        &|_| Err(TreeError::Invalid("lookup failed".into())),
    );
    assert!(result.is_err());
}

#[test]
fn adoption_candidate_needs_external_proof_and_refuses_a_moved_remote_head() {
    let e = env();
    let mut c = e
        .trees
        .create(&seat("w1"), &task(231), &implement("Old"))
        .unwrap();
    let src = c.dir.join("src");
    e.git
        .run(&src, ["checkout", "-b", "codex/q232-other"])
        .unwrap();
    assert_eq!(
        e.trees
            .adoption_candidate(&c.dir, &c.file)
            .unwrap()
            .as_deref(),
        Some("codex/q232-other")
    );
    e.git
        .run(&src, ["checkout", "-b", "codex/q231-new"])
        .unwrap();
    let old = commit(&e.git, &src, "one", "one", "one");
    e.git
        .run(&src, ["push", "origin", "codex/q231-new"])
        .unwrap();
    e.git.run(&src, ["reset", "--hard", "HEAD~1"]).unwrap();
    commit(&e.git, &src, "two", "two", "two");
    e.git
        .run(&src, ["push", "--force", "origin", "codex/q231-new"])
        .unwrap();
    assert!(
        e.trees
            .adopt_branch(&c.dir, &mut c.file, "codex/q231-new", &old)
            .is_err()
    );
    assert_eq!(read_task(&c.dir).unwrap().branch, c.file.branch);
}

#[test]
fn follow_takes_only_a_pushed_branch_named_for_the_task() {
    let e = env();
    let mut c = e
        .trees
        .create(&seat("w1"), &task(231), &implement("Old"))
        .unwrap();
    let src = c.dir.join("src");
    let before = read_task(&c.dir).unwrap();
    // Another task's branch, pushed: not followed.
    e.git
        .run(&src, ["checkout", "-b", "codex/q232-other"])
        .unwrap();
    commit(&e.git, &src, "other", "other", "other");
    e.git
        .run(&src, ["push", "origin", "codex/q232-other"])
        .unwrap();
    assert!(
        !e.trees
            .follow_branch(&c.dir, &mut c.file, "codex/q232-other")
            .unwrap()
    );
    // Its own task's branch, not pushed: not followed.
    e.git
        .run(&src, ["checkout", "-b", "codex/q231-unpushed"])
        .unwrap();
    assert!(
        !e.trees
            .follow_branch(&c.dir, &mut c.file, "codex/q231-unpushed")
            .unwrap()
    );
    assert_eq!(read_task(&c.dir).unwrap(), before);
    // Pushed, and named for the task: followed, at the pushed head.
    let branch = "codex/q231-next";
    e.git.run(&src, ["checkout", "-b", branch]).unwrap();
    let head = commit(&e.git, &src, "next", "next", "next");
    e.git.run(&src, ["push", "origin", branch]).unwrap();
    assert!(e.trees.follow_branch(&c.dir, &mut c.file, branch).unwrap());
    let after = read_task(&c.dir).unwrap();
    assert_eq!(after.branch.as_deref(), Some(branch));
    assert_eq!(after.start, head);
    assert_eq!(
        e.trees.refresh_branch(&c.dir, &after).unwrap(),
        Refresh::Current
    );
}

/// hgl-ai#1859: turn end registers only the task's own branch, clean and at its pushed head.
#[test]
fn a_turn_end_registers_only_the_tasks_clean_pushed_branch() {
    let e = env();
    let mut c = e
        .trees
        .create(&seat("w1"), &task(231), &implement("Old"))
        .unwrap();
    let src = c.dir.join("src");
    let before = read_task(&c.dir).unwrap();
    let register = |file: &mut _| e.trees.register_pushed_branch(&c.dir, file);
    // Still on the recorded branch.
    assert_eq!(register(&mut c.file).unwrap(), None);
    // Pushed and clean, but not named for this task.
    e.git
        .run(&src, ["checkout", "-b", "codex/q999-other"])
        .unwrap();
    e.git
        .run(&src, ["push", "origin", "codex/q999-other"])
        .unwrap();
    assert_eq!(register(&mut c.file).unwrap(), None);
    // The task's name: not on origin, then pushed with a commit left over, then dirty.
    let branch = "codex/q231-next";
    e.git.run(&src, ["checkout", "-b", branch]).unwrap();
    assert!(register(&mut c.file).is_err());
    e.git.run(&src, ["push", "origin", branch]).unwrap();
    commit(&e.git, &src, "x", "x", "x");
    assert!(register(&mut c.file).is_err());
    e.git.run(&src, ["push", "origin", branch]).unwrap();
    std::fs::write(src.join("untracked"), "u").unwrap();
    assert_eq!(register(&mut c.file).unwrap(), None);
    assert_eq!(read_task(&c.dir).unwrap(), before);
    std::fs::remove_file(src.join("untracked")).unwrap();
    assert_eq!(register(&mut c.file).unwrap().as_deref(), Some(branch));
    assert_eq!(read_task(&c.dir).unwrap().branch.as_deref(), Some(branch));
}

#[test]
fn set_branch_re_points_a_clean_pushed_checkout_and_refuses_the_rest() {
    let e = env();
    let mut c = e
        .trees
        .create(&seat("w1"), &task(231), &implement("Old"))
        .unwrap();
    let src = c.dir.join("src");
    let before = read_task(&c.dir).unwrap();
    // The checkout is not on the branch named, the recorded one included (a stale tree).
    e.git.run(&src, ["checkout", "-b", "scratch-x"]).unwrap();
    let recorded = before.branch.clone().unwrap();
    assert!(e.trees.set_branch(&c.dir, &mut c.file, &recorded).is_err());
    assert_eq!(read_task(&c.dir).unwrap(), before);
    assert!(
        e.trees
            .set_branch(&c.dir, &mut c.file, "scratch-y")
            .is_err()
    );
    // On it, but origin lacks it.
    assert!(
        e.trees
            .set_branch(&c.dir, &mut c.file, "scratch-x")
            .is_err()
    );
    assert_eq!(read_task(&c.dir).unwrap(), before);
    // An invalid name.
    assert!(e.trees.set_branch(&c.dir, &mut c.file, "-x").is_err());
    // Pushed with unrelated untracked changes: refused, and unchanged.
    commit(&e.git, &src, "x", "x", "x");
    e.git.run(&src, ["push", "origin", "scratch-x"]).unwrap();
    std::fs::write(src.join("untracked"), "u").unwrap();
    assert!(
        e.trees
            .set_branch(&c.dir, &mut c.file, "scratch-x")
            .is_err()
    );
    assert_eq!(read_task(&c.dir).unwrap(), before);
    std::fs::remove_file(src.join("untracked")).unwrap();
    // Any branch name, as the operator says so; again is not an error.
    e.trees
        .set_branch(&c.dir, &mut c.file, "scratch-x")
        .unwrap();
    assert_eq!(
        read_task(&c.dir).unwrap().branch.as_deref(),
        Some("scratch-x")
    );
    e.trees
        .set_branch(&c.dir, &mut c.file, "scratch-x")
        .unwrap();
}

#[test]
fn detached_recovery_verifies_the_verdict_and_rolls_back_ref_failures() {
    let e = env();
    let c = e
        .trees
        .create(&seat("w1"), &task(231), &implement("Old"))
        .unwrap();
    let branch = c.file.branch.as_deref().unwrap();
    let src = c.dir.join("src");
    let pushed = commit(&e.git, &src, "target", "target", "task head");
    e.git.run(&src, ["push", "origin", branch]).unwrap();
    e.git.run(&src, ["switch", "--detach", "HEAD^"]).unwrap();
    let other = commit(&e.git, &src, "other", "keep", "other task");
    e.git
        .run(&src, ["push", "origin", "HEAD:refs/heads/other"])
        .unwrap();
    e.git.run(&src, ["branch", "-f", branch, &other]).unwrap();
    let check_preserved = || {
        assert_eq!(head(&e, &src), other);
        assert_eq!(
            e.git
                .output(&src, ["symbolic-ref", "-q", "HEAD"])
                .unwrap()
                .code,
            Some(1)
        );
        assert_eq!(
            e.git
                .run(&src, ["rev-parse", &format!("refs/heads/{branch}")])
                .unwrap()
                .trim(),
            other
        );
        assert_eq!(status(&e, &src), "");
        assert_eq!(std::fs::read_to_string(src.join("other")).unwrap(), "keep");
        assert!(!src.join("target").exists());
        assert_eq!(read_task(&c.dir).unwrap(), c.file);
    };
    let verdict = |head: &str| Create::PullRequest {
        branch: branch.to_string(),
        verdict_heads: vec![head.to_string()],
        base: None,
    };
    assert!(
        e.trees
            .create(&seat("w1"), &task(231), &verdict(&other))
            .is_err()
    );
    check_preserved();
    let (faulty, marker) = faulty_trees(&e);
    for command in [
        "ls-remote",
        "fetch",
        "show-ref",
        "rev-list",
        "symbolic-ref",
        // Of the local branch alone.
        "-q",
        "--absolute-git-dir",
        "ls-files",
        "status",
        "read-tree",
        "update-ref",
    ] {
        std::fs::write(&marker, command).unwrap();
        let refreshed = faulty.refresh_branch(&c.dir, &c.file);
        // Only a move that Git refused says something of the checkout. A failed lookup
        // stays an error (hgl-ai#3088).
        if ["read-tree", "update-ref"].contains(&command) {
            assert!(
                matches!(refreshed, Ok(Refresh::Blocked { .. })),
                "{command}: {refreshed:?}"
            );
        } else {
            assert!(
                matches!(
                    refreshed,
                    Err(TreeError::BranchBlocked(_) | TreeError::Git { .. })
                ),
                "{command}: {refreshed:?}"
            );
        }
        check_preserved();
    }
    std::fs::write(&marker, "symbolic-ref").unwrap();
    let made = faulty.create(&seat("w1"), &task(231), &verdict(&pushed));
    assert!(matches!(made, Err(TreeError::Invalid(_))), "{made:?}");
    check_preserved();
    let edits: Vec<_> = (0..9).map(|n| src.join(format!("edit-{n}"))).collect();
    for edit in &edits {
        std::fs::write(edit, "edit").unwrap();
    }
    let refreshed = e.trees.refresh_branch(&c.dir, &c.file).unwrap();
    let Refresh::Blocked {
        files,
        omitted_files,
        ..
    } = refreshed
    else {
        panic!("{refreshed:?}");
    };
    assert_eq!((files.len(), omitted_files), (8, 1));
    for edit in &edits {
        std::fs::remove_file(edit).unwrap();
    }
    check_preserved();
    // Git refuses the final attachment after the local branch and index moved.
    let lock = git_dir(&src).unwrap().join("HEAD.lock");
    std::fs::write(&lock, "").unwrap();
    assert!(matches!(
        e.trees.refresh_branch(&c.dir, &c.file).unwrap(),
        Refresh::Blocked { .. }
    ));
    std::fs::remove_file(lock).unwrap();
    check_preserved();
    let resumed = e
        .trees
        .create(&seat("w1"), &task(231), &verdict(&pushed))
        .unwrap();
    assert_eq!(resumed.pushed_pr_head.as_deref(), Some(pushed.as_str()));
    assert_eq!(head(&e, &src), pushed);
    assert_eq!(
        e.git
            .run(&src, ["symbolic-ref", "--short", "HEAD"])
            .unwrap()
            .trim(),
        branch
    );
}

#[test]
fn adoption_retries_after_interrupted_task_record_write() {
    let e = env();
    let mut c = e
        .trees
        .create(&seat("w1"), &task(231), &implement("Old"))
        .unwrap();
    let src = c.dir.join("src");
    let branch = "codex/q231-new";
    e.git.run(&src, ["checkout", "-b", branch]).unwrap();
    let head = commit(&e.git, &src, "new", "new", "new");
    e.git.run(&src, ["push", "origin", branch]).unwrap();
    let before = read_task(&c.dir).unwrap();
    let tmp = c.dir.join("tmp");
    std::fs::remove_dir(&tmp).unwrap();
    std::fs::write(&tmp, "block the temporary directory").unwrap();
    assert!(
        e.trees
            .adopt_branch(&c.dir, &mut c.file, branch, &head)
            .is_err()
    );
    assert_eq!(read_task(&c.dir).unwrap(), before);
    std::fs::remove_file(tmp).unwrap();
    let mut restarted = read_task(&c.dir).unwrap();
    assert!(
        e.trees
            .adopt_branch(&c.dir, &mut restarted, branch, &head)
            .unwrap()
    );
    assert_eq!(read_task(&c.dir).unwrap().branch.as_deref(), Some(branch));
    assert_eq!(e.git.run(&src, ["rev-parse", "HEAD"]).unwrap().trim(), head);
}

#[test]
fn adoption_refuses_untracked_files() {
    let e = env();
    let mut c = e
        .trees
        .create(&seat("w1"), &task(231), &implement("Old"))
        .unwrap();
    let src = c.dir.join("src");
    let branch = "codex/q231-new";
    e.git.run(&src, ["checkout", "-b", branch]).unwrap();
    let pushed = commit(&e.git, &src, "pushed", "pushed", "pushed");
    e.git.run(&src, ["push", "origin", branch]).unwrap();
    let local = commit(&e.git, &src, "local", "local", "local");
    std::fs::write(src.join("untracked"), "keep").unwrap();
    assert!(
        !e.trees
            .adopt_branch(&c.dir, &mut c.file, branch, &pushed)
            .unwrap()
    );
    assert_eq!(
        e.git.run(&src, ["rev-parse", "HEAD"]).unwrap().trim(),
        local
    );
    assert_eq!(
        std::fs::read_to_string(src.join("untracked")).unwrap(),
        "keep"
    );
}

#[test]
fn adoption_blocks_divergence_and_uncommitted_collisions() {
    for diverged in [false, true] {
        let e = env();
        let mut c = e
            .trees
            .create(&seat("w1"), &task(231), &implement("Old"))
            .unwrap();
        let src = c.dir.join("src");
        let branch = "codex/q231-new";
        e.git.run(&src, ["checkout", "-b", branch]).unwrap();
        e.git.run(&src, ["push", "origin", branch]).unwrap();
        e.git.run(&e.seed, ["checkout", "-b", branch]).unwrap();
        let pushed = commit(&e.git, &e.seed, "collision", "remote", "remote");
        e.git.run(&e.seed, ["push", "origin", branch]).unwrap();
        if diverged {
            commit(&e.git, &src, "local", "local", "local");
        } else {
            std::fs::write(src.join("collision"), "untracked").unwrap();
        }
        let old = read_task(&c.dir).unwrap();
        let head = e.git.run(&src, ["rev-parse", "HEAD"]).unwrap();
        assert!(
            !e.trees
                .adopt_branch(&c.dir, &mut c.file, branch, &pushed)
                .unwrap()
        );
        assert_eq!(read_task(&c.dir).unwrap(), old);
        assert_eq!(e.git.run(&src, ["rev-parse", "HEAD"]).unwrap(), head);
    }
}

#[test]
fn adoption_fast_forwards_without_a_collision() {
    let e = env();
    let mut c = e
        .trees
        .create(&seat("w1"), &task(231), &implement("Old"))
        .unwrap();
    let src = c.dir.join("src");
    let branch = "codex/q231-new";
    e.git.run(&src, ["checkout", "-b", branch]).unwrap();
    e.git.run(&src, ["push", "origin", branch]).unwrap();
    e.git.run(&e.seed, ["checkout", "-b", branch]).unwrap();
    let pushed = commit(&e.git, &e.seed, "remote", "remote", "remote");
    e.git.run(&e.seed, ["push", "origin", branch]).unwrap();
    assert!(
        e.trees
            .adopt_branch(&c.dir, &mut c.file, branch, &pushed)
            .unwrap()
    );
    assert_eq!(
        e.git.run(&src, ["rev-parse", "HEAD"]).unwrap().trim(),
        pushed
    );
}

#[test]
fn adoption_refuses_when_pr_advances_after_lookup() {
    let e = env();
    let mut c = e
        .trees
        .create(&seat("w1"), &task(231), &implement("Old"))
        .unwrap();
    let src = c.dir.join("src");
    let branch = "codex/q231-new";
    e.git.run(&src, ["checkout", "-b", branch]).unwrap();
    let observed = commit(&e.git, &src, "one", "one", "one");
    e.git.run(&src, ["push", "origin", branch]).unwrap();
    let pushed = commit(&e.git, &src, "two", "two", "two");
    e.git.run(&src, ["push", "origin", branch]).unwrap();
    e.git.run(&src, ["reset", "--hard", &observed]).unwrap();
    let before = read_task(&c.dir).unwrap();
    assert!(
        e.trees
            .adopt_branch(&c.dir, &mut c.file, branch, &observed)
            .is_err()
    );
    assert_eq!(read_task(&c.dir).unwrap(), before);
    assert_eq!(
        e.git.run(&src, ["rev-parse", "HEAD"]).unwrap().trim(),
        observed
    );
    assert_ne!(pushed, observed);
}

#[test]
fn adopt_clean_checked_out_pr_branch_and_record_start() {
    let e = env();
    let mut c = e
        .trees
        .create(&seat("w1"), &task(231), &implement("Old"))
        .unwrap();
    let src = c.dir.join("src");
    let branch = "claude/spec-place-assignment";
    e.git.run(&src, ["checkout", "-b", branch]).unwrap();
    let head = commit(&e.git, &src, "new", "new", "new");
    e.git.run(&src, ["push", "origin", branch]).unwrap();
    assert_eq!(
        e.trees
            .adoption_candidate(&c.dir, &c.file)
            .unwrap()
            .as_deref(),
        Some(branch)
    );
    assert!(
        e.trees
            .adopt_branch(&c.dir, &mut c.file, branch, &head)
            .unwrap()
    );
    let file = read_task(&c.dir).unwrap();
    assert_eq!(file.branch.as_deref(), Some(branch));
    assert_eq!(file.start, head);
}

// hgl-ai#538 (PROTO-25, the architect's amendment 2): clean-only removal.

use crate::clean::Clean;

/// A tree of task `n` with the task's work committed and pushed, the bridge's own entries
/// beside `src`. Returns its directory and `HEAD`.
fn pushed_tree(e: &Env, n: u64) -> (PathBuf, String) {
    let c = e
        .trees
        .create(&seat("w1"), &task(n), &implement("Clean removal"))
        .unwrap();
    let src = c.dir.join("src");
    let branch = c.file.branch.clone().unwrap();
    // The task's own content: two trees made in the same second never share a commit id.
    commit(
        &e.git,
        &src,
        "work.txt",
        &format!("done {n}\n"),
        &format!("the work of {n}"),
    );
    push(e, &src, &branch);
    let h = head(e, &src);
    for d in ["tmp", "build/debug", "log", "prompts", "build-logs/1"] {
        std::fs::create_dir_all(c.dir.join(d)).unwrap();
    }
    std::fs::write(c.dir.join("build/debug/out"), "o").unwrap();
    std::fs::write(c.dir.join("turn.lock"), "").unwrap();
    (c.dir, h)
}

/// The clean removal of the tree at `dir` as the bridge runs it, under the lock of `dir`:
/// judged, then (deregistered and) finished.
fn clean(e: &Env, dir: &Path) -> Clean {
    let listed = read_task(dir).unwrap();
    let r = e.trees.remove_if_clean(dir, &listed).unwrap();
    if let Clean::Removed(_, record) = &r {
        assert!(!dir.join("task.json").exists(), "no tree to reuse");
        assert_eq!(
            e.trees.finish_removal(dir, record).unwrap(),
            None,
            "finished"
        );
        assert!(!dir.exists(), "gone");
    }
    r
}

fn exclude(e: &Env, pattern: &str) {
    let info = e.root.join("work/clones/demo/info");
    std::fs::create_dir_all(&info).unwrap();
    let mut text = std::fs::read_to_string(info.join("exclude")).unwrap_or_default();
    text.push_str(pattern);
    text.push('\n');
    std::fs::write(info.join("exclude"), text).unwrap();
}

#[test]
fn a_merged_clean_tree_is_removed_with_its_branch() {
    let e = env();
    let (dir, _) = pushed_tree(&e, 90);
    // Build output git ignores goes with it, at its real root: `target/` beside the
    // tracked `Cargo.toml`, `__pycache__/` beside a `.py` file.
    let src = dir.join("src");
    commit(&e.git, &src, "Cargo.toml", "[package]\n", "a crate");
    std::fs::create_dir_all(src.join("pkg")).unwrap();
    let _h = commit(&e.git, &src, "pkg/m.py", "x = 1\n", "a module");
    push(
        &e,
        &src,
        read_task(&dir).unwrap().branch.as_deref().unwrap(),
    );
    exclude(&e, "target/");
    exclude(&e, "__pycache__/");
    std::fs::create_dir_all(dir.join("src/pkg/__pycache__")).unwrap();
    std::fs::write(dir.join("src/pkg/__pycache__/m.cpython-312.pyc"), "c").unwrap();
    std::fs::create_dir_all(dir.join("src/target/debug")).unwrap();
    std::fs::write(dir.join("src/target/debug/bin"), vec![0u8; 200_000]).unwrap();
    let local = read_task(&dir).unwrap().local().unwrap().to_string();
    let r = clean(&e, &dir);
    let Clean::Removed(rm, _) = r else {
        panic!("{r:?}")
    };
    assert_eq!(rm.salvage, None);
    // Measured before the checkout went (bot review 6124292341).
    assert!(rm.freed_bytes >= 200_000, "freed {}", rm.freed_bytes);
    assert_eq!(rm.local_branch.as_deref(), Some(local.as_str()));
    assert!(!dir.exists());
    let clone = e.root.join("work/clones/demo");
    let list = e.git.run(&clone, ["worktree", "list"]).unwrap();
    assert!(!list.contains("demo-90"), "{list}");
}

#[test]
fn clean_removal_deletes_read_only_go_caches_in_bridge_directories() {
    let e = env();
    let (dir, _h) = pushed_tree(&e, 146);
    read_only_go_cache(&dir.join("tmp/go-mod-cache"));
    read_only_go_cache(&dir.join("build/go-mod-cache"));

    let r = clean(&e, &dir);

    assert!(matches!(r, Clean::Removed(..)), "{r:?}");
    assert!(!dir.exists());
}

/// Amendment 2: a superseded head goes too, when it is an ancestor of the merged pull
/// request's final head (fetched as `refs/pull/12/head`); a head that is not stays.
#[test]
fn a_head_the_merged_pull_request_contains_is_removed() {
    let e = env();
    let (dir, h) = pushed_tree(&e, 96);
    // Another seat carried the branch on, and the pull request merged there.
    let other = e.root.join("other");
    e.git
        .run(
            &e.root,
            [
                "clone",
                "--quiet",
                &e.root.join("demo.git").display().to_string(),
                &other.display().to_string(),
            ],
        )
        .unwrap();
    e.git.run(&other, ["checkout", "--quiet", &h]).unwrap();
    let last = commit(&e.git, &other, "later.txt", "l\n", "later work");
    e.git
        .run(
            &other,
            ["push", "--quiet", "origin", "HEAD:refs/heads/successor"],
        )
        .unwrap();
    let r = clean(&e, &dir);
    assert!(matches!(r, Clean::Removed(..)), "{r:?}");
    assert!(!dir.exists());
    // Not an ancestor: kept.
    let (dir, h) = pushed_tree(&e, 97);
    let clone = e.root.join("work/clones/demo");
    assert!(
        !e.git
            .check(&clone, ["merge-base", "--is-ancestor", &h, &last])
            .unwrap(),
        "the fixture: not an ancestor"
    );
    e.git
        .run(
            &other,
            [
                "push",
                "origin",
                "--delete",
                read_task(&dir).unwrap().branch.as_deref().unwrap(),
            ],
        )
        .unwrap();
    let r = clean(&e, &dir);
    assert!(
        matches!(&r, Clean::Kept(w) if w.contains("unpushed HEAD")),
        "{r:?}"
    );
    assert!(dir.exists());
}

/// Every rule keeps the tree when it does not hold (review 6123947379 and the decision on
/// #538: an ignored draft under src, an extra file beside src).
#[test]
fn anything_that_could_be_lost_keeps_the_tree() {
    type Setup = fn(&Env, &Path, &str) -> Option<()>;
    let cases: [(&str, Setup); 23] = [
        ("no commits of the task", |e, d, _| {
            let start = read_task(d).unwrap().start;
            e.git
                .run(&d.join("src"), ["reset", "--quiet", "--hard", &start])
                .unwrap();
            None
        }),
        ("handoff.md beside src", |_, d, _| {
            std::fs::write(d.join("handoff.md"), "notes").unwrap();
            None
        }),
        ("ignored notes/", |e, d, _| {
            exclude(e, "notes/");
            std::fs::create_dir_all(d.join("src/notes")).unwrap();
            std::fs::write(d.join("src/notes/draft.md"), "draft").unwrap();
            None
        }),
        ("untracked new.txt", |_, d, _| {
            std::fs::write(d.join("src/new.txt"), "n").unwrap();
            None
        }),
        ("uncommitted changes", |_, d, _| {
            std::fs::write(d.join("src/work.txt"), "edited").unwrap();
            None
        }),
        ("uncommitted changes", |e, d, _| {
            std::fs::write(d.join("src/work.txt"), "staged").unwrap();
            e.git.run(&d.join("src"), ["add", "work.txt"]).unwrap();
            None
        }),
        ("uncommitted changes", |_, d, _| {
            std::fs::remove_file(d.join("src/work.txt")).unwrap();
            None
        }),
        ("unpushed HEAD", |e, d, _| {
            // A local commit beyond the merged head, never pushed.
            commit(&e.git, &d.join("src"), "more.txt", "m\n", "local only");
            None
        }),
        ("in progress (MERGE_HEAD)", |e, d, h| {
            let g = e
                .git
                .run(&d.join("src"), ["rev-parse", "--absolute-git-dir"])
                .unwrap();
            std::fs::write(Path::new(g.trim()).join("MERGE_HEAD"), h).unwrap();
            None
        }),
        ("skip-worktree or assume-unchanged", |e, d, _| {
            e.git
                .run(
                    &d.join("src"),
                    ["update-index", "--skip-worktree", "work.txt"],
                )
                .unwrap();
            None
        }),
        ("skip-worktree or assume-unchanged", |e, d, _| {
            e.git
                .run(
                    &d.join("src"),
                    ["update-index", "--assume-unchanged", "work.txt"],
                )
                .unwrap();
            None
        }),
        ("cannot be read", |_, d, _| {
            std::fs::write(d.join("src/.git"), "gitdir: ../missing-metadata\n").unwrap();
            None
        }),
        // Sendback 7167: build output only at its real root.
        ("ignored notes/build/ is not build output", |e, d, _| {
            exclude(e, "build/");
            std::fs::create_dir_all(d.join("src/notes/build")).unwrap();
            std::fs::write(d.join("src/notes/build/draft.md"), "draft").unwrap();
            None
        }),
        ("ignored target/ is not build output", |e, d, _| {
            // No `Cargo.toml` beside it.
            exclude(e, "target/");
            std::fs::create_dir_all(d.join("src/target")).unwrap();
            std::fs::write(d.join("src/target/draft.md"), "draft").unwrap();
            None
        }),
        ("ignored target/draft.md is not build output", |e, d, _| {
            exclude(e, "*.md");
            std::fs::create_dir_all(d.join("src/target")).unwrap();
            std::fs::write(d.join("src/target/draft.md"), "draft").unwrap();
            None
        }),
        ("ignored orphan.pyc is not build output", |e, d, _| {
            exclude(e, "*.pyc");
            std::fs::write(d.join("src/orphan.pyc"), "no source beside it").unwrap();
            None
        }),
        // Sendback 7167: a symlink or FIFO named like a bridge directory is not one.
        ("tmp beside src is not the bridge's", |_, d, _| {
            std::fs::remove_dir_all(d.join("tmp")).unwrap();
            std::os::unix::fs::symlink(d.join("src"), d.join("tmp")).unwrap();
            None
        }),
        ("build beside src is not the bridge's", |_, d, _| {
            std::fs::remove_dir_all(d.join("build")).unwrap();
            let ok = std::process::Command::new("mkfifo")
                .arg(d.join("build"))
                .status()
                .unwrap();
            assert!(ok.success());
            None
        }),
        // r6 on 213acbce: each allowlisted name of its own type only.
        ("ignored build is not build output", |e, d, _| {
            exclude(e, "/build");
            std::fs::write(d.join("src/build"), "a plain file").unwrap();
            None
        }),
        ("ignored notes.pyc/ is not build output", |e, d, _| {
            exclude(e, "*.pyc");
            std::fs::create_dir_all(d.join("src/notes.pyc")).unwrap();
            std::fs::write(d.join("src/notes.pyc/draft.md"), "draft").unwrap();
            None
        }),
        ("log beside src is not the bridge's", |_, d, _| {
            std::fs::remove_dir_all(d.join("log")).unwrap();
            std::fs::write(d.join("log"), "notes").unwrap();
            None
        }),
        ("start is not a commit id", |_, d, _| {
            let mut f = read_task(d).unwrap();
            f.start = "not-a-commit".into();
            crate::write_task(d, &f).unwrap();
            None
        }),
        // A warning from git status: it could not read a directory.
        ("cannot be read", |_, d, _| {
            use std::os::unix::fs::PermissionsExt;
            let locked = d.join("src/locked");
            std::fs::create_dir_all(&locked).unwrap();
            std::fs::write(locked.join("draft.md"), "draft").unwrap();
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
            None
        }),
    ];
    for (i, (why, setup)) in cases.into_iter().enumerate() {
        let e = env();
        let n = 100 + i as u64;
        let (dir, h) = pushed_tree(&e, n);
        setup(&e, &dir, &h);
        let r = clean(&e, &dir);
        if let Ok(m) = std::fs::symlink_metadata(dir.join("src/locked")) {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(m.permissions().mode() & 0o777, 0, "clean-keep changed it");
            let mut p = m.permissions();
            p.set_mode(0o755);
            std::fs::set_permissions(dir.join("src/locked"), p).unwrap();
        }
        match r {
            Clean::Kept(reason) => assert!(reason.contains(why), "case {i}: {reason}"),
            Clean::Removed(..) => panic!("case {i} ({why}): removed"),
        }
        assert!(dir.join("task.json").is_file(), "case {i}: kept whole");
    }
}

/// r6 on 213acbce: the directory the caller locked must be the tree's own path, and its
/// `task.json` the listed one.
#[test]
fn a_lock_or_record_of_another_tree_keeps_it() {
    let e = env();
    let (dir, _h) = pushed_tree(&e, 130);
    let (other, _) = pushed_tree(&e, 131);
    let listed = read_task(&dir).unwrap();
    let r = e.trees.remove_if_clean(&other, &listed).unwrap();
    assert!(
        matches!(&r, Clean::Kept(w) if w.contains("locked directory")),
        "{r:?}"
    );
    let mut stale = listed.clone();
    stale.seq = Some(stale.seq.unwrap_or(0) + 1);
    let r = e.trees.remove_if_clean(&dir, &stale).unwrap();
    assert!(
        matches!(&r, Clean::Kept(w) if w.contains("not the listed tree")),
        "{r:?}"
    );
    assert!(dir.join("src/work.txt").exists() && other.join("src/work.txt").exists());
}

/// A clean removal stopped at its commit point, before git removed the checkout: the
/// record (and verified `HEAD`) in place of `task.json`.
fn stop_before_git(dir: &Path, head: &str) {
    let f = read_task(dir).unwrap();
    let c = serde_json::json!({ "task": f, "head": head });
    std::fs::write(
        dir.join(crate::clean::CLEANING_FILE),
        serde_json::to_string(&c).unwrap(),
    )
    .unwrap();
    std::fs::remove_file(dir.join("task.json")).unwrap();
}

/// Each state a stopped clean removal can leave (r6 on 213acbce and 8693d96e, bot 4748783568),
/// resumed by the report and by a create through the same gates, never forced, never
/// reused as a removed tree.
#[test]
fn a_stopped_clean_removal_resumes_through_its_gates() {
    let e = env();

    // Stopped after git removed the checkout: listed as no tree. A create finishes it and
    // makes the tree anew; the old removal's finish then leaves the new tree alone.
    let (dir, _h) = pushed_tree(&e, 132);
    let listed = read_task(&dir).unwrap();
    let r = e.trees.remove_if_clean(&dir, &listed).unwrap();
    let Clean::Removed(_, record) = r else {
        panic!("{r:?}")
    };
    assert!(!dir.join("task.json").exists() && !dir.join("src").exists());
    let listing = e.trees.list().unwrap();
    assert!(
        listing
            .iter()
            .find(|t| t.dir == dir)
            .unwrap()
            .file
            .is_none()
    );
    let c = e
        .trees
        .create(&seat("w1"), &task(132), &implement("Clean removal"))
        .unwrap();
    assert!(!c.reused, "made anew");
    assert!(e.trees.finish_removal(&dir, &record).unwrap().is_some());
    assert!(c.dir.join("task.json").is_file());

    // Stopped before git removed the checkout, and a file added since (the bot's case): a
    // create makes it a live tree again and reuses it, the file whole.
    let (dir, h) = pushed_tree(&e, 133);
    stop_before_git(&dir, &h);
    std::fs::write(dir.join("src/late.txt"), "late").unwrap();
    let c = e
        .trees
        .create(&seat("w1"), &task(133), &implement("Clean removal"))
        .unwrap();
    assert!(c.reused, "the same tree, live again");
    assert!(dir.join("src/late.txt").exists());
    assert!(!dir.join(crate::clean::CLEANING_FILE).exists());

    // The same state resumed by the report: live again and judged from the start; the
    // untracked file keeps it (an ignored draft would too), registered as it was.
    let (dir, h) = pushed_tree(&e, 134);
    stop_before_git(&dir, &h);
    std::fs::write(dir.join("src/late.txt"), "late").unwrap();
    let r = e.trees.resume_clean(&dir).unwrap();
    assert!(
        matches!(&r, Clean::Kept(w) if w.contains("untracked late.txt")),
        "{r:?}"
    );
    assert!(dir.join("task.json").is_file() && dir.join("src/late.txt").exists());
    // Without it, removed as any tree would be.
    std::fs::remove_file(dir.join("src/late.txt")).unwrap();
    stop_before_git(&dir, &h);
    let r = e.trees.resume_clean(&dir).unwrap();
    assert!(matches!(r, Clean::Removed(..)), "{r:?}");

    // Sendback 7207: the checkout present, an uncommitted change to a tracked file, and the
    // record. The report keeps it, and a create reuses it; the change survives both.
    let (dir, h) = pushed_tree(&e, 141);
    stop_before_git(&dir, &h);
    std::fs::write(dir.join("src/work.txt"), "an uncommitted edit\n").unwrap();
    let r = e.trees.resume_clean(&dir).unwrap();
    assert!(
        matches!(&r, Clean::Kept(w) if w.contains("uncommitted changes")),
        "{r:?}"
    );
    stop_before_git(&dir, &h);
    let c = e
        .trees
        .create(&seat("w1"), &task(141), &implement("Clean removal"))
        .unwrap();
    assert!(c.reused);
    assert_eq!(
        std::fs::read_to_string(dir.join("src/work.txt")).unwrap(),
        "an uncommitted edit\n"
    );

    // A later commit made while stopped is judged too: not in the merged pull request.
    let (dir, h) = pushed_tree(&e, 135);
    stop_before_git(&dir, &h);
    commit(
        &e.git,
        &dir.join("src"),
        "later.txt",
        "l\n",
        "a later commit",
    );
    let r = e.trees.resume_clean(&dir).unwrap();
    assert!(
        matches!(&r, Clean::Kept(w) if w.contains("unpushed HEAD")),
        "{r:?}"
    );

    // Stopped between writing the record and unlinking `task.json`: the tree is live. The
    // report judges it as any tree, the stale record gone; a create reuses it.
    let (dir, h) = pushed_tree(&e, 136);
    stop_before_git(&dir, &h);
    crate::write_task(&dir, &read_task_after_stop(&dir)).unwrap();
    let c = e
        .trees
        .create(&seat("w1"), &task(136), &implement("Clean removal"))
        .unwrap();
    assert!(c.reused);
    assert!(!dir.join(crate::clean::CLEANING_FILE).exists());
    stop_before_git(&dir, &h);
    crate::write_task(&dir, &read_task_after_stop(&dir)).unwrap();
    assert!(matches!(clean(&e, &dir), Clean::Removed(..)));

    // Checkout gone, and an entry not the bridge's added since: kept whole, by the report,
    // by the finish and by a create.
    let (dir, _h) = pushed_tree(&e, 137);
    let listed = read_task(&dir).unwrap();
    let Clean::Removed(_, record) = e.trees.remove_if_clean(&dir, &listed).unwrap() else {
        panic!("removed")
    };
    std::fs::write(dir.join("notes.md"), "notes").unwrap();
    let why = e.trees.finish_removal(&dir, &record).unwrap();
    assert!(why.is_some_and(|w| w.contains("notes.md")));
    let r = e.trees.resume_clean(&dir).unwrap();
    assert!(
        matches!(&r, Clean::Kept(w) if w.contains("notes.md")),
        "{r:?}"
    );
    let err = e
        .trees
        .create(&seat("w1"), &task(137), &implement("Clean removal"))
        .unwrap_err();
    assert!(err.to_string().contains("notes.md"), "{err}");
    assert!(dir.join("notes.md").exists());
}

/// r6 on 4f2c2a31 (4748954170): anything at `task.json` that is not a readable record of
/// this tree (a directory here) keeps the stopped removal, its record and the checkout's
/// uncommitted file; neither the report nor a create treats it as absent.
#[test]
fn an_unreadable_task_json_keeps_a_stopped_removal() {
    let e = env();
    let (dir, h) = pushed_tree(&e, 142);
    stop_before_git(&dir, &h);
    std::fs::create_dir(dir.join("task.json")).unwrap();
    std::fs::write(dir.join("src/late.txt"), "late").unwrap();
    let r = e.trees.resume_clean(&dir).unwrap();
    assert!(
        matches!(&r, Clean::Kept(w) if w.contains("not a readable record")),
        "{r:?}"
    );
    let err = e
        .trees
        .create(&seat("w1"), &task(142), &implement("Clean removal"))
        .unwrap_err();
    assert!(err.to_string().contains("not a readable record"), "{err}");
    assert!(dir.join("src/late.txt").exists());
    assert!(dir.join(crate::clean::CLEANING_FILE).is_file());
}

/// r6 on 4f2c2a31 (4748954174): restoring `task.json` writes a fresh temporary file of its
/// own; a file someone saved as `task.json.tmp` is not opened, and keeps the directory.
#[test]
fn restoring_task_json_never_touches_a_sibling_file() {
    let e = env();
    let (dir, h) = pushed_tree(&e, 143);
    stop_before_git(&dir, &h);
    std::fs::write(dir.join("task.json.tmp"), "mine").unwrap();
    let r = e.trees.resume_clean(&dir).unwrap();
    assert!(
        matches!(&r, Clean::Kept(w) if w.contains("task.json.tmp beside src")),
        "{r:?}"
    );
    assert!(
        e.trees
            .create(&seat("w1"), &task(143), &implement("Clean removal"))
            .is_err()
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("task.json.tmp")).unwrap(),
        "mine"
    );
    assert!(dir.join("src/work.txt").exists());
}

/// r6 on 38410847 (round 5): the last step leaves the task's path by one rename, so no stop
/// leaves an unrecognized directory there: before it, the whole directory with its record
/// (resumed as any stopped removal); after it, nothing at the path, and a retired directory
/// neither a listing nor a create takes for a tree. A foreign file in a partial directory
/// keeps it from a create.
#[test]
fn the_last_step_leaves_the_path_by_one_rename() {
    let e = env();
    let (dir, _h) = pushed_tree(&e, 144);
    let listed = read_task(&dir).unwrap();
    let Clean::Removed(_, record) = e.trees.remove_if_clean(&dir, &listed).unwrap() else {
        panic!("removed")
    };
    // Before the rename: recognized, and a file added since keeps it.
    std::fs::write(dir.join("handoff.md"), "notes").unwrap();
    let why = e.trees.finish_removal(&dir, &record).unwrap();
    assert!(why.is_some_and(|w| w.contains("handoff.md")));
    std::fs::remove_file(dir.join("handoff.md")).unwrap();
    assert_eq!(e.trees.finish_removal(&dir, &record).unwrap(), None);
    assert!(!dir.exists());
    let seat_dir = dir.parent().unwrap();
    let left: Vec<_> = std::fs::read_dir(seat_dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(crate::clean::RETIRED))
        .collect();
    assert!(left.is_empty(), "{left:?}");
    // A stop right after the rename: a retired directory with the record and the lock.
    let (dir, _h) = pushed_tree(&e, 145);
    let listed = read_task(&dir).unwrap();
    assert!(matches!(
        e.trees.remove_if_clean(&dir, &listed).unwrap(),
        Clean::Removed(..)
    ));
    let retired = seat_dir.join(format!("{}demo-145.1.1", crate::clean::RETIRED));
    std::fs::rename(&dir, &retired).unwrap();
    assert!(
        e.trees.list().unwrap().iter().all(|t| t.dir != retired),
        "not a tree"
    );
    let c = e
        .trees
        .create(&seat("w1"), &task(145), &implement("Clean removal"))
        .unwrap();
    assert!(!c.reused, "made anew at the free path");
    assert!(
        retired.join(crate::clean::CLEANING_FILE).is_file(),
        "untouched"
    );
    // A partial directory at a task's path with a foreign file: a create keeps it.
    let partial = e.root.join("work/w1/demo-146");
    std::fs::create_dir_all(partial.join("tmp")).unwrap();
    std::fs::write(partial.join("handoff.md"), "notes").unwrap();
    let err = e
        .trees
        .create(&seat("w1"), &task(146), &implement("Clean removal"))
        .unwrap_err();
    assert!(err.to_string().contains("handoff.md"), "{err}");
    assert!(partial.join("handoff.md").exists());
}

/// r6 on 38410847 (round 5, P1): before a tree is replaced or removed (a new review's fresh
/// tree, `landed`, `tree remove`), a directory at `task.json` keeps it all, and a stopped
/// clean removal is resumed first, never removed as a tree.
#[test]
fn a_replace_never_removes_a_directory_it_cannot_read_as_this_tree() {
    let e = env();
    e.git
        .run(&e.seed, ["checkout", "--quiet", "-b", "feat"])
        .unwrap();
    let head = commit(&e.git, &e.seed, "feature.txt", "f\n", "feature");
    e.git
        .run(&e.seed, ["push", "--quiet", "origin", "feat"])
        .unwrap();
    e.git.run(&e.seed, ["checkout", "--quiet", "main"]).unwrap();
    let review = Create::Review {
        head: head.clone(),
        base: None,
        stamp: None,
    };
    let c = e.trees.create(&seat("r1"), &task(147), &review).unwrap();
    std::fs::remove_file(c.dir.join("task.json")).unwrap();
    std::fs::create_dir(c.dir.join("task.json")).unwrap();
    std::fs::write(c.dir.join("handoff.md"), "notes").unwrap();
    let err = e.trees.remove(&seat("r1"), &task(147), true).unwrap_err();
    assert!(err.to_string().contains("not a readable record"), "{err}");
    let err = e
        .trees
        .create(&seat("r1"), &task(147), &review)
        .unwrap_err();
    assert!(err.to_string().contains("not a readable record"), "{err}");
    assert!(c.dir.join("handoff.md").exists() && c.dir.join("src").is_dir());
    // An implementor tree stopped mid clean removal, its checkout there with an edit:
    // `remove` (as `landed` would) resumes it first, salvaging as for any live tree.
    let (dir, h) = pushed_tree(&e, 148);
    stop_before_git(&dir, &h);
    std::fs::write(dir.join("src/work.txt"), "an uncommitted edit\n").unwrap();
    let rm = e
        .trees
        .remove(&seat("w1"), &task(148), false)
        .unwrap()
        .unwrap();
    assert!(
        rm.salvage.is_some(),
        "salvaged, as a live tree's removal is"
    );
}

#[test]
fn a_tree_is_taken_while_a_listing_measures_its_place() {
    let e = env();
    let make = serde_json::json!({"task":task(12),"create":{"kind":"implement","title":"Fix"},
        "user":{"kind":"turn","seat":{"kind":"worker","role":"impl","repo":"demo","issue":12},
            "turn":"20261219T103000Z-impl"}});
    let dir = PathBuf::from(e.trees.take(&make, false).unwrap()["dir"].as_str().unwrap());
    let mut taken = false;
    let rows = e
        .trees
        .rows_measured(None, |measured| {
            assert_eq!(measured, dir);
            // Asked without waiting first: a held lock fails here, where the
            // take would wait on it for ever.
            let place = dir.parent().unwrap();
            let free = crate::lock::FileLock::try_turn(e.trees.layout().root(), place).unwrap();
            assert!(free.is_some(), "the listing holds the place lock");
            drop(free);
            e.trees.take(&make, false).unwrap();
            taken = true;
            tree_sizes(measured)
        })
        .unwrap();
    assert!(taken);
    assert_eq!(rows.as_array().unwrap().len(), 1);
}

/// r6 on 38410847 (round 5): a FIFO at `task.json` cannot stall the listing; the tree is
/// listed with no record.
#[test]
fn a_fifo_at_task_json_does_not_stall_the_listing() {
    let e = env();
    let (dir, _) = pushed_tree(&e, 149);
    std::fs::remove_file(dir.join("task.json")).unwrap();
    let ok = std::process::Command::new("mkfifo")
        .arg(dir.join("task.json"))
        .status()
        .unwrap();
    assert!(ok.success());
    let remote = Remote {
        clone_url: format!("{}/{{repo}}.git", e.root.display()),
        branch_prefix: "codex/".into(),
    };
    let trees = Trees::with(
        Layout::new(e.root.join("work")).unwrap(),
        "build-1",
        &remote,
        e.git.clone(),
    );
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(trees.list().map(|l| {
            l.into_iter()
                .map(|t| (t.dir, t.file.is_some()))
                .collect::<Vec<_>>()
        }));
    });
    let listed = rx
        .recv()
        .expect("listed without waiting on the FIFO")
        .unwrap();
    assert!(listed.contains(&(dir, false)), "{listed:?}");
}

/// The record read from a stopped removal's directory, as the removal had it.
fn read_task_after_stop(dir: &Path) -> crate::TaskFile {
    let v: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(dir.join(crate::clean::CLEANING_FILE)).unwrap(),
    )
    .unwrap();
    serde_json::from_value(v["task"].clone()).unwrap()
}

/// r6 on 8693d96e: a stopped removal's record is read only as a regular file naming the
/// directory locked; a FIFO, or a record naming another tree, keeps it without waiting or
/// touching that tree.
#[test]
fn a_stopped_removal_record_must_be_this_directorys_own() {
    let e = env();
    let (dir, h) = pushed_tree(&e, 138);
    let (other, _) = pushed_tree(&e, 139);
    // A record naming tree 139, in tree 138's directory.
    let f = read_task(&other).unwrap();
    let c = serde_json::json!({ "task": f, "head": h });
    std::fs::write(
        dir.join(crate::clean::CLEANING_FILE),
        serde_json::to_string(&c).unwrap(),
    )
    .unwrap();
    std::fs::remove_file(dir.join("task.json")).unwrap();
    let r = e.trees.resume_clean(&dir).unwrap();
    assert!(
        matches!(&r, Clean::Kept(w) if w.contains("names another tree")),
        "{r:?}"
    );
    assert!(other.join("task.json").is_file() && dir.join("src/work.txt").exists());
    // A FIFO in its place: refused at once.
    std::fs::remove_file(dir.join(crate::clean::CLEANING_FILE)).unwrap();
    let ok = std::process::Command::new("mkfifo")
        .arg(dir.join(crate::clean::CLEANING_FILE))
        .status()
        .unwrap();
    assert!(ok.success());
    let (tx, rx) = std::sync::mpsc::channel();
    let remote = Remote {
        clone_url: format!("{}/{{repo}}.git", e.root.display()),
        branch_prefix: "codex/".into(),
    };
    let trees = Trees::with(
        Layout::new(e.root.join("work")).unwrap(),
        "build-1",
        &remote,
        e.git.clone(),
    );
    let d = dir.clone();
    std::thread::spawn(move || {
        let _ = tx.send(trees.resume_clean(&d).map(|c| format!("{c:?}")));
    });
    let r = rx
        .recv()
        .expect("returned without waiting on the FIFO")
        .unwrap();
    assert!(r.contains("Kept"), "{r}");
    assert!(dir.join("src/work.txt").exists());
}

/// r6 on 213acbce: the branch goes only when no other live tree names it (and, by one
/// `update-ref -d` with the old value, only while its tip is still the verified `HEAD`).
#[test]
fn a_branch_another_tree_names_is_kept() {
    let e = env();
    let clone = e.root.join("work/clones/demo");
    let (dir, h) = pushed_tree(&e, 134);
    let b = read_task(&dir).unwrap().local().unwrap().to_string();
    let (other, _) = pushed_tree(&e, 135);
    let mut f = read_task(&other).unwrap();
    f.local_branch = Some(b.clone());
    crate::write_task(&other, &f).unwrap();
    let Clean::Removed(rm, _) = clean(&e, &dir) else {
        panic!("removed")
    };
    assert_eq!(rm.local_branch, None);
    let tip = e
        .git
        .run(&clone, ["rev-parse", &format!("refs/heads/{b}")])
        .unwrap();
    assert_eq!(tip.trim(), h, "kept for the other tree");
}

/// Amendment 2: a review tree goes when its checkout is still the commit it was made at
/// and its pull request is merged or closed. A reviewer's untracked test program keeps it.
#[test]
fn a_review_tree_goes_when_untouched_and_its_pull_request_is_done() {
    let e = env();
    e.git
        .run(&e.seed, ["checkout", "--quiet", "-b", "feat"])
        .unwrap();
    let head = commit(&e.git, &e.seed, "feature.txt", "f\n", "feature");
    e.git
        .run(&e.seed, ["push", "--quiet", "origin", "feat"])
        .unwrap();
    e.git.run(&e.seed, ["checkout", "--quiet", "main"]).unwrap();
    for (n, probe, removed) in [(92, false, true), (94, true, false)] {
        let c = e
            .trees
            .create(
                &seat("r1"),
                &task(n),
                &Create::Review {
                    head: head.clone(),
                    base: None,
                    stamp: None,
                },
            )
            .unwrap();
        if probe {
            std::fs::write(c.dir.join("src/probe.rs"), "fn main() {}").unwrap();
        }
        let r = clean(&e, &c.dir);
        assert_eq!(matches!(r, Clean::Removed(..)), removed, "{n}: {r:?}");
        assert_eq!(c.dir.exists(), !removed, "{n}");
    }
    // r6 on 213acbce: a reviewer's clean commit moves HEAD from `start`; kept, closed or not.
    let c = e
        .trees
        .create(
            &seat("r1"),
            &task(99),
            &Create::Review {
                head: head.clone(),
                base: None,
                stamp: None,
            },
        )
        .unwrap();
    commit(
        &e.git,
        &c.dir.join("src"),
        "probe.rs",
        "fn main() {}\n",
        "a probe",
    );
    let r = clean(&e, &c.dir);
    assert!(
        matches!(&r, Clean::Kept(w) if w.contains("HEAD is not the commit")),
        "{r:?}"
    );
    assert!(c.dir.join("src/probe.rs").exists());
}

/// hgl-ai#538 (PROTO-25 rule 6): removal salvages first and stops when salvage fails: the
/// tree, its uncommitted change and its record stay, and a removal once git works salvages
/// the change before the tree goes.
#[test]
fn a_failed_salvage_stops_the_removal() {
    let e = env();
    let w1 = e
        .trees
        .create(&seat("w1"), &task(86), &implement("Salvage first"))
        .unwrap();
    let src = w1.dir.join("src");
    std::fs::write(src.join("edited.txt"), "unsaved work\n").unwrap();
    let (faulty, marker) = faulty_trees(&e);
    std::fs::write(&marker, "diff").unwrap();
    assert!(faulty.remove(&seat("w1"), &task(86), false).is_err());
    std::fs::remove_file(&marker).unwrap();
    assert_eq!(
        std::fs::read_to_string(src.join("edited.txt")).unwrap(),
        "unsaved work\n"
    );
    assert!(w1.dir.join("task.json").is_file(), "the tree is whole");
    let removed = e
        .trees
        .remove(&seat("w1"), &task(86), false)
        .unwrap()
        .unwrap();
    assert!(!w1.dir.exists());
    let saved = std::fs::read_to_string(removed.salvage.expect("salvaged")).unwrap();
    assert!(saved.contains("unsaved work"), "{saved}");
}

/// Review 6123430846 (data loss): a real checkout with an uncommitted file whose worktree
/// metadata is missing cannot be salvaged: the removal fails and the tree, its file and its
/// record stay. A checkout holding nothing but `.git` has nothing to lose and goes.
#[test]
fn a_checkout_salvage_cannot_read_is_kept() {
    let e = env();
    let w1 = e
        .trees
        .create(&seat("w1"), &task(87), &implement("Missing metadata"))
        .unwrap();
    let src = w1.dir.join("src");
    std::fs::write(src.join("edited.txt"), "unsaved work\n").unwrap();
    std::fs::write(src.join(".git"), "gitdir: ../missing-metadata\n").unwrap();
    let err = e.trees.remove(&seat("w1"), &task(87), false).unwrap_err();
    assert!(err.to_string().contains("cannot be salvaged"), "{err}");
    assert_eq!(
        std::fs::read_to_string(src.join("edited.txt")).unwrap(),
        "unsaved work\n"
    );
    assert!(w1.dir.join("task.json").is_file(), "the tree is whole");
    // No `.git` at all, files present: kept too.
    std::fs::remove_file(src.join(".git")).unwrap();
    assert!(e.trees.remove(&seat("w1"), &task(87), false).is_err());
    assert!(src.join("edited.txt").exists());
}

/// r6 on 8cd2481b: git output that is not UTF-8 decodes lossily, and two names can then
/// map to one path: an ignored `target/` in a directory with no crate, judged by the crate
/// of another directory. Such output keeps the tree.
#[cfg(target_os = "linux")]
#[test]
fn git_output_that_is_not_utf8_keeps_the_tree() {
    use std::os::unix::ffi::OsStrExt;
    let e = env();
    let (dir, _) = pushed_tree(&e, 140);
    let src = dir.join("src");
    let lossy = src.join("a\u{FFFD}");
    std::fs::create_dir_all(&lossy).unwrap();
    commit(
        &e.git,
        &src,
        "a\u{FFFD}/Cargo.toml",
        "[package]\n",
        "a crate",
    );
    push(
        &e,
        &src,
        read_task(&dir).unwrap().branch.as_deref().unwrap(),
    );
    exclude(&e, "target/");
    std::fs::create_dir_all(lossy.join("target")).unwrap();
    let raw = src.join(std::ffi::OsStr::from_bytes(b"a\xff"));
    std::fs::create_dir_all(raw.join("target")).unwrap();
    std::fs::write(raw.join("target/draft.md"), "no crate here").unwrap();
    let r = clean(&e, &dir);
    assert!(
        matches!(&r, Clean::Kept(w) if w.contains("cannot be read")),
        "{r:?}"
    );
    assert!(raw.join("target/draft.md").exists());
}

#[test]
fn late_wake_salvages_only_its_own_tree_and_preserves_an_intervening_push() {
    let e = env();
    let (who, task) = (seat("w1"), task(413));
    let created = e.trees.create(&who, &task, &implement("sleep")).unwrap();
    let file = read_task(&created.dir).unwrap();
    let branch = file.branch.as_deref().unwrap();
    let src = created.dir.join("src");
    // The successor pushes while this host has private commits and dirty files.
    e.git.run(&e.seed, ["checkout", "-b", branch]).unwrap();
    let pushed = commit(&e.git, &e.seed, "next", "successor", "successor");
    e.git.run(&e.seed, ["push", "origin", branch]).unwrap();
    commit(&e.git, &src, "private", "private work", "unpublished");
    std::fs::write(src.join("dirty"), "scratch").unwrap();
    assert!(
        e.trees
            .remove_generation(
                &who,
                &task,
                false,
                Some(("wrong-generation", file.seq, file.handoff_seq))
            )
            .unwrap()
            .is_none()
    );
    let generation = Some((file.created_at.as_str(), file.seq, file.handoff_seq));
    assert!(
        e.trees
            .remove_generation(&who, &task, false, generation)
            .unwrap()
            .unwrap()
            .salvage
            .is_some()
    );
    assert!(
        e.trees
            .remove_generation(&who, &task, false, generation)
            .unwrap()
            .is_none()
    );
    assert_eq!(origin_head(&e, branch), pushed);
    let patches = salvaged(&e, "w1", 413);
    assert_eq!(patches.len(), 1);
    assert!(patches[0].contains("private work") && patches[0].contains("scratch"));
}

/// hgl-ai#4780: a file of another user stays in a retired place, whatever is asked. The work
/// is saved, so what is left holds neither the task's next life nor `salvage/`.
#[test]
fn a_retired_place_with_a_file_that_cannot_go_stands_aside() {
    use crate::place::{Place, publish};
    let e = env();
    let p = Place::parse(&e.trees, "build-1=demo=12").unwrap();
    let left = p.retired().join("demo-12/tmp");
    std::fs::create_dir_all(&left).unwrap();
    std::fs::write(left.join("theirs"), "x").unwrap();
    let journal = serde_json::json!({"result":{"key":p.key,"salvage":null},"old":null,"life":7,
        "unknown":false,"saved":[],"files":[],"disposal":"delete"});
    publish(&p.journal_path(&p.retired()), &journal).unwrap();
    let why = TreeError::Remove {
        path: left,
        uid: 55_000,
        detail: "denied".into(),
    };
    let done = e.trees.leave_rest(&p, journal, &why).unwrap();
    assert!(done["salvage"].is_null());
    assert!(!p.retired().exists() && !e.root.join("work/salvage").exists());
    assert!(p.removed().unwrap());
    assert_eq!(p.life().unwrap().life, 7);
    // Asked again (hgl-ai#4950).
    let Err(TreeError::Gone(_, again)) = e.trees.remove_place(&p.key, true) else {
        panic!("not gone")
    };
    assert_eq!(*again, done);
}

/// hgl-ai#4780: only the journal of this removal deletes a place. The mark of an earlier
/// one, or a journal that lost a part, keeps what may be the only copy.
#[test]
fn a_retired_place_goes_only_by_the_word_of_its_own_journal() {
    use crate::place::{Place, publish};
    use serde_json::{Value, json};
    let key = "build-1=demo=12";
    let whole = json!({"result":{"key":key,"salvage":null},"old":null,"life":8,"unknown":false,
        "saved":[],"files":[],"disposal":"delete"});
    // Each names a kept directory of tree's own, and one part that does not fit.
    let keep = |e: &Env, salvage: Value, life: Value| {
        let kept = json!(e.root.join("work/salvage/kept-x"));
        json!({"result":{"key":key,"salvage":salvage},"old":null,"life":life,"unknown":false,
            "saved":[kept],"kept":kept,"disposal":"keep"})
    };
    type Damage<'a> = &'a dyn Fn(&Env) -> Option<Value>;
    let damaged: [Damage; 9] = [
        &|_| None,
        // A directory in its place.
        &|_| Some(Value::Null),
        &|_| Some(json!({"result":{"key":key}})),
        &|_| {
            let mut journal = whole.clone();
            journal["disposal"] = "keep".into();
            journal["kept"] = "elsewhere/kept-x".into();
            Some(journal)
        },
        &|_| {
            // The patch that it names is not there.
            let mut journal = whole.clone();
            journal["result"]["salvage"] = "missing.patch".into();
            journal["saved"] = json!(["missing.patch"]);
            Some(journal)
        },
        &|e| {
            // The receipt does not name the directory with the rest.
            let mut journal = keep(e, "missing.patch".into(), 8.into());
            journal["saved"] = json!(["missing.patch", journal["kept"]]);
            Some(journal)
        },
        &|e| Some(keep(e, Value::Null, 8.into())),
        &|e| Some(keep(e, "elsewhere".into(), 8.into())),
        &|e| {
            let kept = json!(e.root.join("work/salvage/kept-x"));
            Some(keep(e, kept, Value::Null))
        },
    ];
    for journal in damaged {
        let e = env();
        let p = Place::parse(&e.trees, "build-1=demo=12").unwrap();
        std::fs::create_dir_all(p.dir.join("src")).unwrap();
        std::fs::write(p.dir.join("src/draft"), "draft").unwrap();
        let mut earlier = whole.clone();
        earlier["life"] = 7.into();
        publish(&p.mark(), &earlier).unwrap();
        publish(&p.root.join("life.json"), &json!({"life":8})).unwrap();
        e.trees.commit_removal(&p, &whole).unwrap();
        let path = p.journal_path(&p.retired());
        match journal(&e) {
            Some(Value::Null) => {
                std::fs::remove_file(&path).unwrap();
                std::fs::create_dir(&path).unwrap();
                std::fs::write(path.join("held"), "held").unwrap();
            }
            Some(journal) => publish(&path, &journal).unwrap(),
            None => std::fs::remove_file(&path).unwrap(),
        }
        assert!(e.trees.remove_place(&p.key, false).is_err());
        assert!(p.retired().join("demo-12/src/draft").is_file());
        let done = e.trees.remove_place(&p.key, true).unwrap();
        let kept = PathBuf::from(done["salvage"].as_str().unwrap());
        assert!(kept.join("demo-12/src/draft").is_file());
        assert_eq!(p.life().unwrap().life, 8);
        assert!(!p.life().unwrap().unknown && p.removed().unwrap());
    }
}

/// hgl-ai#4780: a removal that stopped under an earlier version saved work that may be
/// nowhere else. The operator gets it with the rest, and a reopening waits for both.
#[test]
fn an_earlier_versions_removal_keeps_its_patch() {
    use crate::place::{Place, publish};
    let e = env();
    let p = Place::parse(&e.trees, "build-1=demo=12").unwrap();
    std::fs::create_dir_all(p.retired().join("demo-12/src")).unwrap();
    std::fs::write(p.retired().join("demo-12/src/rest"), "rest").unwrap();
    let patch = e.root.join("work/salvage/task-demo-12.patch");
    let copies = serde_json::json!({"dir":"files-x","files":["notes"],"left":[]});
    std::fs::create_dir_all(patch.parent().unwrap()).unwrap();
    std::fs::write(&patch, "staged").unwrap();
    let journal = serde_json::json!({"result":{"key":p.key,"salvage":patch,"kept":copies},"old":null,"life":8,"opened":[]});
    let path = p.journal_path(&p.retired());
    publish(&path, &journal).unwrap();
    assert!(e.trees.remove_place(&p.key, false).is_err());
    // A stop before the new journal leaves the old one where the retry finds it.
    let clone = e.root.join("work/clones/demo");
    std::fs::create_dir_all(&clone).unwrap();
    std::fs::write(clone.join("worktrees"), "no directory").unwrap();
    assert!(e.trees.remove_place(&p.key, true).is_err());
    let left: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(left, journal);
    std::fs::remove_dir_all(&clone).unwrap();
    let done = e.trees.remove_place(&p.key, true).unwrap();
    assert_eq!(done["salvage"], serde_json::json!(patch));
    assert_eq!(done["kept"], copies);
    let kept = PathBuf::from(done["rest"].as_str().unwrap());
    assert!(kept.join("demo-12/src/rest").is_file());
    assert_eq!(p.life().unwrap().life, 8);
    // The receipt alone guards both.
    let mark = std::fs::read_to_string(p.mark()).unwrap();
    let mut mark: serde_json::Value = serde_json::from_str(&mark).unwrap();
    mark.as_object_mut().unwrap().remove("saved");
    mark.as_object_mut().unwrap().remove("kept");
    publish(&p.mark(), &mark).unwrap();
    for (n, saved) in [&patch, &kept].into_iter().enumerate() {
        let why = e.trees.reopen(&p.key, "again").unwrap_err().to_string();
        let name = saved.file_name().unwrap().to_str().unwrap();
        assert!(why.contains(name), "{why}");
        std::fs::rename(saved, e.root.join(format!("dealt-with-{n}"))).unwrap();
    }
    e.trees.reopen(&p.key, "again").unwrap();
}

/// hgl-ai#4780: a gate tree that neither goes nor moves holds the move of its place. It
/// never lands in `salvage/`.
#[test]
fn a_gate_tree_that_cannot_be_separated_holds_the_move() {
    use crate::place::{Place, publish};
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;
    let e = env();
    let p = Place::parse(&e.trees, "build-1=demo=12").unwrap();
    let retired = p.retired();
    for tree in ["demo-12", "demo-12-gate"] {
        std::fs::create_dir_all(retired.join(tree).join("src")).unwrap();
        std::fs::write(retired.join(tree).join("src/draft"), "draft").unwrap();
    }
    let kept = e.root.join("work/salvage/kept-x");
    std::fs::create_dir_all(&kept).unwrap();
    let journal = json!({"result":{"key":p.key,"salvage":kept},"old":null,"life":8,"unknown":false,
        "saved":[kept],"kept":kept,"disposal":"keep","why":"test"});
    publish(&p.journal_path(&retired), &journal).unwrap();
    let mode = |mode| {
        let mode = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(&retired, mode).unwrap();
    };
    mode(0o500);
    let stopped = e.trees.finish_place(&p);
    mode(0o700);
    assert!(stopped.is_err());
    assert!(retired.join("demo-12/src/draft").is_file());
    assert_eq!(std::fs::read_dir(&kept).unwrap().count(), 0);
    e.trees.finish_place(&p).unwrap();
    assert!(kept.join("demo-12/src/draft").is_file());
    assert!(!kept.join("demo-12-gate").exists() && !retired.exists());
}

/// hgl-ai#4780: the operator's command for a tree of v2 ends a removal that stopped behind
/// its salvage, and still names that.
#[test]
fn a_legacy_removal_that_stops_at_each_retry_is_ended() {
    // The deletion of the tree can take its record first, or stop only when all is gone.
    for lost in ["nothing", "record", "record's text", "tree"] {
        let e = env();
        let (_w1, _src1, src2, branch) = two_trees(&e, 92);
        std::fs::write(src2.join("dirty.txt"), "unsaved\n").unwrap();
        let lock = e
            .root
            .join(format!("work/clones/demo/refs/heads/{branch}@w2.lock"));
        std::fs::write(&lock, "").unwrap();
        let remove = || e.trees.legacy_remove("w2", "demo", "92", false);
        let dir = e.root.join("work/w2/demo-92");
        let Err(TreeError::Stalled(_, way)) = remove() else {
            panic!("a locked branch ends no first attempt");
        };
        assert!(way.contains("The same command again"), "{way}");
        match lost {
            "record's text" => std::fs::write(dir.join(REMOVING_FILE), "{").unwrap(),
            "record" => std::fs::remove_file(dir.join(REMOVING_FILE)).unwrap(),
            "tree" => std::fs::remove_dir_all(&dir).unwrap(),
            _ => assert!(dir.join(REMOVING_FILE).is_file()),
        }
        let gone = remove().unwrap();
        assert!(!dir.exists(), "{lost}");
        assert_eq!(gone["branch"], branch.as_str(), "{lost}");
        let patch = std::fs::read_to_string(gone["salvage"].as_str().unwrap()).unwrap();
        assert!(patch.contains("unsaved"), "{patch}");
        assert!(matches!(remove(), Err(TreeError::Refused("gone", _))));
        std::fs::remove_file(&lock).unwrap();
        let made = e
            .trees
            .create(&seat("w2"), &task(92), &implement("Paths"))
            .unwrap();
        assert!(!made.reused);
    }
}

/// hgl-ai#4780: the note of an earlier salvage says nothing of work that came after it, also
/// beside a set-aside record that cannot be read.
#[test]
fn a_salvage_note_alone_discards_no_later_work() {
    for (committed, damaged) in [(false, false), (false, true), (true, false), (true, true)] {
        let e = env();
        let (_w1, _src1, src2, branch) = two_trees(&e, 91);
        let dir = e.root.join("work/w2/demo-91");
        let earlier = e.root.join("work/salvage/earlier.patch");
        std::fs::create_dir_all(earlier.parent().unwrap()).unwrap();
        std::fs::write(&earlier, "earlier").unwrap();
        let file = read_task(&dir).unwrap();
        crate::keep::note_salvage(&dir, Some(&earlier), &file, committed).unwrap();
        let tip = commit(&e.git, &src2, "mine.txt", "mine\n", "later commit");
        std::fs::write(src2.join("later.txt"), "later work\n").unwrap();
        std::fs::remove_file(dir.join(TASK_FILE)).unwrap();
        if damaged {
            std::fs::write(dir.join(REMOVING_FILE), "{").unwrap();
        }
        let gone = e.trees.legacy_remove("w2", "demo", "91", false).unwrap();
        assert!(!dir.exists());
        let salvage = PathBuf::from(gone["salvage"].as_str().unwrap());
        let later = if committed {
            assert_eq!(salvage, earlier);
            PathBuf::from(gone["rest"].as_str().unwrap()).join("src/later.txt")
        } else {
            salvage
        };
        let later = std::fs::read_to_string(later).unwrap();
        assert!(later.contains("later work"), "{later}");
        // Only a record that can be read gives up the branch.
        let clone = e.root.join("work/clones/demo");
        let own = format!("refs/heads/{branch}@w2");
        assert_eq!(e.git.run(&clone, ["rev-parse", &own]).unwrap().trim(), tip);
    }
}

/// hgl-ai#4780: a set-aside record of another tree gives up nothing of that tree.
#[test]
fn a_foreign_set_aside_record_deletes_no_branch() {
    let e = env();
    let (_w1, _src1, _src2, _branch) = two_trees(&e, 90);
    let (dir, other) = (
        e.root.join("work/w2/demo-90"),
        e.root.join("work/w1/demo-89"),
    );
    let foreign = e
        .trees
        .create(&seat("w1"), &task(89), &implement("Other"))
        .unwrap();
    let branch = foreign.file.local().unwrap().to_owned();
    let tip = commit(&e.git, &foreign.dir.join("src"), "mine", "mine", "mine");
    // Nobody has the branch now, and only the shared clone holds its commit.
    std::fs::rename(other.join(TASK_FILE), dir.join(REMOVING_FILE)).unwrap();
    std::fs::remove_dir_all(&other).unwrap();
    std::fs::remove_file(dir.join(TASK_FILE)).unwrap();
    let gone = e.trees.legacy_remove("w2", "demo", "90", false).unwrap();
    assert!(!dir.exists() && gone["local_branch"].is_null());
    let clone = e.root.join("work/clones/demo");
    let name = format!("refs/heads/{branch}");
    assert_eq!(e.git.run(&clone, ["rev-parse", &name]).unwrap().trim(), tip);
}

/// A place with a private commit and different edits in the index and the file. Its `Trees`
/// run the shell text of the returned file, while that exists, just after Git has written a
/// bundle, `$a`: the staged patch is there then, and the write of the outer patch is next.
fn staged_work(e: &Env) -> (Trees, PathBuf, PathBuf) {
    let make = serde_json::json!({"task":task(12),"create":{"kind":"implement","title":"Fix"},
        "user":{"kind":"turn","seat":{"kind":"worker","role":"impl","repo":"demo","issue":12},
            "turn":"20261219T103000Z-impl"}});
    let dir = PathBuf::from(e.trees.take(&make, false).unwrap()["dir"].as_str().unwrap());
    std::fs::remove_file(dir.join("user.json")).unwrap();
    let src = dir.join("src");
    commit(&e.git, &src, "mine", "mine\n", "mine");
    std::fs::write(src.join("mine"), "staged only\n").unwrap();
    e.git.run(&src, ["add", "mine"]).unwrap();
    std::fs::write(src.join("mine"), "unstaged instead\n").unwrap();
    let (trees, hook) = faulty_trees(e);
    let script = r#"#!/bin/sh
git "$@" || exit
[ -e "$HGL_TEST_FAIL_ARG" ] || exit 0
for a in "$@"; do
    case "$a" in *.bundle) . "$HGL_TEST_FAIL_ARG" ;; esac
done
"#;
    // Written by another process, as in `faulty_trees`.
    let written = std::process::Command::new("sh")
        .args(["-c", r#"printf %s "$1" >"$2""#, "sh", script])
        .arg(e.root.join("git-faulty"))
        .status()
        .unwrap();
    assert!(written.success());
    (trees, hook, dir)
}

/// The names in `salvage/` that end in `kind`, sorted.
fn salvage_names(e: &Env, kind: &str) -> Vec<String> {
    let mut names: Vec<_> = std::fs::read_dir(e.root.join("work/salvage"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.ends_with(kind))
        .collect();
    names.sort();
    names
}

/// The way that a failed removal of [`staged_work`] names.
fn failed_salvage(trees: &Trees) -> String {
    let result = trees.remove_place("build-1=demo=12", true);
    let Err(TreeError::Stalled(_, way)) = result else {
        panic!("{result:?}")
    };
    way
}

/// hgl-ai#5097: the staged changes are saved first. Where the write of the outer patch fails,
/// the error or the record of the kept place names their patch, and a retry writes no other.
#[test]
fn a_staged_patch_of_a_salvage_that_fails_is_named() {
    let e = env();
    let (trees, hook, dir) = staged_work(&e);
    // The outer patch's name leads nowhere, so its write fails. A directory in the place of
    // the journal stops the removal that keeps the place whole too.
    std::fs::write(&hook, r#"ln -s missing/x "${a%.bundle}.patch""#).unwrap();
    let journal = dir.parent().unwrap().join(".removal.json");
    std::fs::create_dir(&journal).unwrap();
    let way = failed_salvage(&trees);
    let patches = salvage_names(&e, ".patch");
    assert_eq!(patches.len(), 1, "{patches:?}");
    let staged = e.root.join("work/salvage").join(&patches[0]);
    let text = std::fs::read_to_string(&staged).unwrap();
    assert!(text.contains("+staged only"), "{text}");
    for way in [way, failed_salvage(&trees)] {
        assert!(way.contains(&format!("salvage/{}", patches[0])), "{way}");
        assert!(way.contains("tree-remove"), "{way}");
        assert!(dir.join("src/mine").is_file());
        assert_eq!(salvage_names(&e, ".patch"), patches);
        assert!(salvage_names(&e, ".bundle").is_empty());
    }

    std::fs::remove_dir(&journal).unwrap();
    let done = trees.remove_place("build-1=demo=12", true).unwrap();
    let kept = done["salvage"].as_str().unwrap();
    let note = std::fs::read(format!("{kept}.json")).unwrap();
    let note: serde_json::Value = serde_json::from_slice(&note).unwrap();
    let files = note["files"].as_array().unwrap();
    assert_eq!(files.len(), 1, "{note}");
    assert_eq!(files[0]["path"], serde_json::json!(staged));
    assert_eq!(salvage_names(&e, ".patch"), patches);
    assert!(Path::new(kept).join("demo-12/src/mine").is_file());
}

/// Review of #5104: the directory can turn read-only between the bundle and the outer patch,
/// and the place can be out of sight when the journal fails. The error names each file.
#[test]
fn a_failed_salvage_names_what_it_cannot_delete_or_see() {
    use std::os::unix::fs::PermissionsExt as _;
    for (at, mode, patches) in [("salvage", "500", 1), (".tasks", "000", 2)] {
        let e = env();
        let (trees, hook, dir) = staged_work(&e);
        let shut = e.root.join("work").join(at);
        assert!(at == "salvage" || dir.starts_with(&shut));
        // From the bundle's path: the shell reads no name as text of its own.
        let text = format!(r#"chmod {mode} "${{a%/*}}/../{at}""#);
        std::fs::write(&hook, text).unwrap();
        let way = failed_salvage(&trees);
        std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(dir.join("src/mine").is_file());
        let saved = salvage_names(&e, ".patch");
        assert_eq!(saved.len(), patches, "{at}: {saved:?}");
        let bundles = salvage_names(&e, ".bundle");
        assert_eq!(bundles.len(), 1, "{at}: {bundles:?}");
        for name in saved.iter().chain(&bundles) {
            assert!(way.contains(&format!("salvage/{name}")), "{at}: {way}");
        }
        // The retry takes the same staged patch again.
        std::fs::remove_file(&hook).unwrap();
        trees.remove_place("build-1=demo=12", true).unwrap();
        assert_eq!(salvage_names(&e, ".patch").len(), 2, "{at}");
    }
}

#[test]
fn health_command_reports_healthy_host_plain_and_json() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let work = root.join("work");
    std::fs::create_dir(&work).unwrap();
    let host = root.join("host.toml");
    std::fs::write(
        &host,
        format!(
            "[tree]\nhost='host-a'\nwork_root='{}'\nclone_url='{}/{{repo}}.git'\n",
            work.display(),
            root.display()
        ),
    )
    .unwrap();

    let call = |args: &[&str]| {
        let host_str = host.to_str().unwrap().to_owned();
        let mut argv = vec!["--host-file".to_owned(), host_str];
        argv.extend(args.iter().map(|s| (*s).to_owned()));
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = hgl_ai_kit::command::run(
            &crate::command::Tree,
            &argv,
            &mut std::io::empty(),
            &mut out,
            &mut err,
        );
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    };

    let (code, out, err) = call(&["tree", "health"]);
    assert_eq!((code, err.as_str()), (0, ""), "{out}");
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 5, "{out}");
    assert!(lines[1].starts_with("ok   settings:"), "{out}");
    assert!(lines[2].starts_with("ok   work-root:"), "{out}");
    assert!(lines[3].starts_with("ok   git:"), "{out}");
    assert!(lines[4].starts_with("ok   locks:"), "{out}");

    fn check_name(c: &serde_json::Value) -> &str {
        c["name"].as_str().unwrap()
    }

    for args in [&["tree", "health", "--json"][..], &["health", "--json"][..]] {
        let (code, out, err) = call(args);
        assert_eq!((code, err.as_str()), (0, ""), "{args:?}: {out}");
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["unit"], "tree");
        assert_eq!(v["version"], env!("CARGO_PKG_VERSION"));
        let checks = v["checks"].as_array().unwrap();
        let names: Vec<_> = checks.iter().map(check_name).collect();
        assert_eq!(names, ["settings", "work-root", "git", "locks"]);
        assert!(checks.iter().all(|c| c["level"] == "ok"), "{v}");
    }
}

#[test]
fn health_command_detects_bad_settings_work_root_git_locks_and_usage() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let host = root.join("host.toml");

    let run = |host_file: &Path, args: &[&str], stdin: &str, path_env: Option<&str>| {
        let host_str = host_file.to_str().unwrap().to_owned();
        let mut argv = vec!["--host-file".to_owned(), host_str];
        argv.extend(args.iter().map(|s| (*s).to_owned()));
        let mut parsed = hgl_ai_kit::command::parse(&argv, &mut stdin.as_bytes());
        if let (Ok(ctx), Some(path)) = (&mut parsed, path_env) {
            ctx.env.insert("PATH".into(), path.into());
        }
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = hgl_ai_kit::command::run_parsed(
            &crate::command::Tree,
            &argv,
            parsed,
            &mut std::io::empty(),
            &mut out,
            &mut err,
        );
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    };

    // Missing host file fails settings.
    let missing_host = root.join("absent.toml");
    let (code, out, _) = run(&missing_host, &["tree", "health", "--json"], "", None);
    assert_eq!(code, hgl_ai_kit::command::EXIT_FAIL);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["checks"][0]["name"], "settings");
    assert_eq!(v["checks"][0]["level"], "fail");

    // Missing work_root fails work-root without creating it.
    let missing_work = root.join("no-such-work");
    std::fs::write(
        &host,
        format!(
            "[tree]\nhost='host-a'\nwork_root='{}'\nclone_url='{}/{{repo}}.git'\n",
            missing_work.display(),
            root.display()
        ),
    )
    .unwrap();
    let (code, out, _) = run(&host, &["tree", "health", "--json"], "", None);
    assert_eq!(code, hgl_ai_kit::command::EXIT_FAIL);
    assert!(!missing_work.exists());
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["checks"][1]["name"], "work-root");
    assert_eq!(v["checks"][1]["level"], "fail");

    // Non-directory work_root fails work-root.
    let file_work = root.join("work-file");
    std::fs::write(&file_work, "not a dir").unwrap();
    std::fs::write(
        &host,
        format!(
            "[tree]\nhost='host-a'\nwork_root='{}'\nclone_url='{}/{{repo}}.git'\n",
            file_work.display(),
            root.display()
        ),
    )
    .unwrap();
    let (code, out, _) = run(&host, &["tree", "health", "--json"], "", None);
    assert_eq!(code, hgl_ai_kit::command::EXIT_FAIL);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["checks"][1]["level"], "fail");

    // Healthy work_root with empty PATH fails git check cleanly.
    let work = root.join("work");
    std::fs::create_dir(&work).unwrap();
    std::fs::write(
        &host,
        format!(
            "[tree]\nhost='host-a'\nwork_root='{}'\nclone_url='{}/{{repo}}.git'\n",
            work.display(),
            root.display()
        ),
    )
    .unwrap();
    let empty_bin = root.join("empty-bin");
    std::fs::create_dir(&empty_bin).unwrap();
    let (code, out, _) = run(
        &host,
        &["tree", "health", "--json"],
        "",
        Some(empty_bin.to_str().unwrap()),
    );
    assert_eq!(code, hgl_ai_kit::command::EXIT_FAIL);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let git_check = v["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "git")
        .unwrap();
    assert_eq!(git_check["level"], "fail", "{v}");

    // Live held Git lock is not flagged as stale; once released it warns as stale without removal.
    let stale_lock = work.join("clones/demo/refs/heads/main.lock");
    std::fs::create_dir_all(stale_lock.parent().unwrap()).unwrap();
    std::fs::write(&stale_lock, "").unwrap();
    let held = std::fs::File::open(&stale_lock).unwrap();
    let (code, out, _) = run(&host, &["tree", "health", "--json"], "", None);
    assert_eq!(code, 0, "{out}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let locks = v["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "locks")
        .unwrap();
    assert_eq!(locks["level"], "ok", "{v}");
    let detail = locks["detail"].as_str().unwrap();
    assert!(detail.contains("1 active git lock held"), "{detail}");
    drop(held);

    let (code, out, _) = run(&host, &["tree", "health", "--json"], "", None);
    assert_eq!(code, 0, "{out}");
    assert!(stale_lock.exists());
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let locks = v["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "locks")
        .unwrap();
    assert_eq!(locks["level"], "warn", "{v}");
    let detail = locks["detail"].as_str().unwrap();
    assert!(
        detail.contains("(stale)") || detail.contains("(status unknown)"),
        "{detail}"
    );

    // Extra positional argument and --request (even with malformed JSON) return EXIT_USAGE.
    let (code, out, err) = run(&host, &["tree", "health", "unexpected"], "", None);
    assert_eq!(code, hgl_ai_kit::command::EXIT_USAGE);
    assert!(out.is_empty());
    assert!(err.contains("usage: tree health [--json]"), "{err}");

    let h = host.to_str().unwrap();
    let raw = ["--host-file", h, "tree", "health", "--request", "-"];
    let raw_args: Vec<String> = raw.into_iter().map(str::to_owned).collect();
    let mut bad_json = b"{not valid json".as_slice();
    let (mut out_buf, mut err_buf) = (Vec::new(), Vec::new());
    let code = crate::command::run_args(
        &raw_args,
        hgl_ai_kit::command::parse,
        &mut bad_json,
        &mut out_buf,
        &mut err_buf,
    );
    assert_eq!(code, hgl_ai_kit::command::EXIT_USAGE);
    assert!(out_buf.is_empty());
    let err = String::from_utf8(err_buf).unwrap();
    assert!(err.contains("usage: tree health [--json]"), "{err}");
}

/// Only the helper opens the writer. Its open releases the injected deadline,
/// and EOF after cancellation proves that killing the leader alone did not suffice.
fn stalled_git(e: &mut Env) -> std::sync::mpsc::Receiver<std::fs::File> {
    use std::os::unix::fs::PermissionsExt;
    let alive = e.root.join("alive");
    let block = e.root.join("block");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&alive)
            .arg(&block)
            .status()
            .unwrap()
            .success()
    );
    let runner = &mut e.trees.git.git;
    runner.program = e.root.join("transport");
    runner
        .env
        .push(("ALIVE".into(), alive.clone().into_os_string()));
    runner.env.push(("BLOCK".into(), block.into_os_string()));
    std::fs::write(
        &runner.program,
        r#"#!/bin/sh
case "$*" in
    "ls-remote "*|"submodule --quiet update --init "*) ;;
    *) exec git "$@" ;;
esac
sh -c 'exec 3>"$ALIVE"; read -r line <"$BLOCK"' &
wait
"#,
    )
    .unwrap();
    std::fs::set_permissions(&runner.program, std::fs::Permissions::from_mode(0o700)).unwrap();
    let (send, receive) = std::sync::mpsc::channel();
    crate::git_remote::EXPIRE_AFTER.with(|hook| {
        hook.set(Some(Box::new(move || {
            send.send(std::fs::File::open(alive).unwrap()).unwrap();
        })))
    });
    receive
}

fn helper_exited(ready: std::sync::mpsc::Receiver<std::fs::File>) {
    use std::io::Read;
    let mut pipe = ready.try_recv().expect("transport started");
    assert_eq!(pipe.read(&mut [0]).unwrap(), 0);
}

#[test]
fn a_stalled_transport_cannot_hold_a_changed_checkout_at_free() {
    let mut e = env();
    let make = serde_json::json!({"task":task(12),"create":{"kind":"implement","title":"Fix"},
        "user":{"kind":"turn","seat":{"kind":"worker","role":"impl","repo":"demo","issue":12},
            "turn":"20261219T103000Z-impl"}});
    let dir = PathBuf::from(e.trees.take(&make, false).unwrap()["dir"].as_str().unwrap());
    let p = crate::place::Place::parse(&e.trees, "build-1=demo=12").unwrap();
    p.keep_head(
        e.git
            .run(&dir.join("src"), ["rev-parse", "HEAD"])
            .unwrap()
            .trim(),
    )
    .unwrap();
    commit(&e.git, &dir.join("src"), "change", "new", "change");
    let ready = stalled_git(&mut e);
    let request = serde_json::json!({"key":p.key,"user":make["user"]});
    assert_eq!(e.trees.free(&request).unwrap()["freed"], true);
    helper_exited(ready);
    assert!(!dir.join("user.json").exists());
    assert!(!dir.join("pushed-head.json").exists());
    assert_eq!(e.trees.free(&request).unwrap()["freed"], false);
}

#[test]
fn initial_submodule_fill_stops_a_stalled_helper() {
    let mut e = env();
    let (dir, _) = pushed_tree(&e, 12);
    let src = dir.join("src");
    let pin = e.git.run(&src, ["rev-parse", "HEAD"]).unwrap();
    std::fs::write(
        src.join(".gitmodules"),
        "[submodule \"lib\"]\npath = sub\nurl = ../lib.git\n",
    )
    .unwrap();
    e.git.run(&src, ["add", ".gitmodules"]).unwrap();
    e.git
        .run(
            &src,
            [
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{},sub", pin.trim()),
            ],
        )
        .unwrap();
    let ready = stalled_git(&mut e);
    let _lock = e.trees.lock_clone("demo").unwrap();
    assert!(
        e.trees
            .fill_submodules(&src, crate::submodule::Fill::Copy)
            .is_err()
    );
    helper_exited(ready);
}
