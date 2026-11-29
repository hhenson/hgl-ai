//! Git lifecycle against a local bare "remote" (no network).

use super::testing::{commit, git, remote};
use super::*;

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
    let github = Github {
        clone_url: format!("{}/{{repo}}.git", root.display()),
        ..Github::default()
    };
    let trees = Trees::with(
        Layout::new(root.join("work")).unwrap(),
        "build-1",
        &github,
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
            &Create::Review { head, base: None }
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

#[test]
fn missing_head_fails_and_leaves_nothing() {
    let e = env();
    let head = "0123456789abcdef0123456789abcdef01234567".to_string();
    let r = e
        .trees
        .create(&seat("r1"), &task(6), &Create::Review { head, base: None });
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
fn listing_and_staleness() {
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
    let recs: Vec<TreeRecord> = l.into_iter().map(|t| t.record).collect();
    let now = chrono::Utc::now();
    let closed = |_: &str, n: u64, _: bool| Some(n == 4);
    let s = stale::stale(&recs, now, std::time::Duration::from_secs(3600), &closed);
    assert_eq!(s.len(), 1);
    assert_eq!(s[0].record.task.issue, 4);
    let later = now + chrono::Duration::hours(2);
    assert_eq!(
        stale::stale(
            &recs,
            later,
            std::time::Duration::from_secs(3600),
            &stale::Unknown
        )
        .len(),
        2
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
    let e = env();
    let c = e
        .trees
        .create(&seat("w1"), &task(1), &implement("One"))
        .unwrap();
    let src = c.dir.join("src");
    std::fs::write(src.join("dirty.txt"), "wip\n").unwrap();
    let gitdir = git_dir(&src).unwrap();
    std::fs::write(gitdir.join("index.lock"), "").unwrap();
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
    std::fs::write(&lock, "").unwrap();
    let again = e
        .trees
        .create(&seat("w1"), &task(2), &implement("Two"))
        .unwrap();
    assert!(again.reused);
    assert!(!lock.exists());
    assert!(again.record.size_bytes > 0, "a kept tree is measured too");
    // One a live process holds is left alone.
    std::fs::write(&lock, "").unwrap();
    let _held = std::fs::File::open(&lock).unwrap();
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
    assert!(
        w1.dir.join("src/w2.txt").exists(),
        "the unpushed work follows"
    );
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
        Refresh::Blocked { why, files } => {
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
        Refresh::Blocked { why, files } => {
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
        Refresh::Blocked { why, files } => {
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
        &Github::default(),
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
    let guard = e.trees.lock_clone("demo").unwrap();
    let inherited = guard.0.try_clone().unwrap();
    let path = e.trees.layout.root().join("clones/.locks/demo.lock");
    let child = |expect: bool| {
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "tests::clone_lock_child"])
            .env("HGL_TEST_CLONE_LOCK", &path);
        if expect {
            cmd.env("HGL_TEST_EXPECT_LOCK", "1");
        } else {
            cmd.env_remove("HGL_TEST_EXPECT_LOCK");
        }
        assert!(cmd.status().unwrap().success());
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
            Refresh::Blocked { why, files } => {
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
