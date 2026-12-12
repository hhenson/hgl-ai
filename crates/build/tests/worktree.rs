//! A worktree job's checkout (hgl-ai#1321): the local executor fetches a commit object that
//! is on no branch and not on `origin` from a host-local git directory or bundle into the
//! change's build slot, and leaves the requester's worktree, index and branches as they
//! were. Real git processes: integration tier only (hgl-ai#305).

#![cfg(feature = "integration-tests")]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use hgl_ai_build::exec::local::Local;
use hgl_ai_build::exec::{Checkout, Executor, Prep};
use hgl_ai_tree::Git;

fn git_env(dir: &Path, env: &[(&str, &Path)], args: &[&str]) -> String {
    let mut c = Command::new("git");
    c.args([
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@example.invalid",
        "-c",
        "commit.gpgsign=false",
    ])
    .args(args)
    .current_dir(dir);
    for (k, v) in env {
        c.env(k, v);
    }
    let o = c.output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

fn git(dir: &Path, args: &[&str]) -> String {
    git_env(dir, &[], args)
}

/// Every file under `dir` with its size, modification time and content: what a read-only
/// fetch must leave as it found it.
fn fingerprint(dir: &Path) -> BTreeMap<PathBuf, (u64, std::time::SystemTime, Vec<u8>)> {
    fn walk(
        base: &Path,
        dir: &Path,
        out: &mut BTreeMap<PathBuf, (u64, std::time::SystemTime, Vec<u8>)>,
    ) {
        for e in std::fs::read_dir(dir).unwrap() {
            let e = e.unwrap();
            let m = e.metadata().unwrap();
            let rel = e.path().strip_prefix(base).unwrap().to_path_buf();
            if m.is_dir() {
                walk(base, &e.path(), out);
            } else {
                let body = std::fs::read(e.path()).unwrap();
                out.insert(rel, (m.len(), m.modified().unwrap(), body));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

/// A commit of `seat`'s worktree as it stands (tracked, changed and new files), made with
/// a private index and no ref: no branch moves, and the real index is not read or written.
fn snapshot(seat: &Path, private_index: &Path) -> String {
    let env: &[(&str, &Path)] = &[("GIT_INDEX_FILE", private_index)];
    git_env(seat, env, &["read-tree", "HEAD"]);
    git_env(seat, env, &["add", "-A"]);
    let tree = git_env(seat, env, &["write-tree"]);
    git(
        seat,
        &[
            "commit-tree",
            &tree,
            "-p",
            "HEAD",
            "-m",
            "worktree snapshot",
        ],
    )
}

struct Rig {
    _tmp: Option<tempfile::TempDir>,
    root: PathBuf,
    origin: PathBuf,
    seat: PathBuf,
    ex: Local,
}

impl Rig {
    /// A pushed `main` of two files, and a seat's clone of it with a changed file, a new
    /// file and a staged change that no commit has.
    fn new() -> Rig {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let mut rig = Self::at(root);
        rig._tmp = Some(tmp);
        rig
    }

    fn at(root: PathBuf) -> Rig {
        let root = root.canonicalize().unwrap();
        let origin = root.join("origin.git");
        std::fs::create_dir_all(&origin).unwrap();
        git(&origin, &["init", "--quiet", "--bare", "-b", "main"]);
        git(
            &root,
            &["clone", "--quiet", origin.to_str().unwrap(), "seat"],
        );
        let seat = root.join("seat");
        git(&seat, &["checkout", "--quiet", "-b", "main"]);
        std::fs::write(seat.join("keep.txt"), "kept\n").unwrap();
        std::fs::write(seat.join("edit.txt"), "pushed\n").unwrap();
        git(&seat, &["add", "."]);
        git(&seat, &["commit", "--quiet", "-m", "pushed"]);
        git(&seat, &["push", "--quiet", "origin", "main"]);
        std::fs::write(seat.join("edit.txt"), "edited, not committed\n").unwrap();
        std::fs::write(seat.join("new.txt"), "new, untracked\n").unwrap();
        std::fs::write(seat.join("staged.txt"), "staged\n").unwrap();
        git(&seat, &["add", "staged.txt"]);
        let ex = Local::new(root.join("builder"), BTreeMap::new(), Git::default());
        Rig {
            _tmp: None,
            root,
            origin,
            seat,
            ex,
        }
    }

    /// The builder as another OS user: git there treats every repository the builder does
    /// not own as foreign (`GIT_TEST_ASSUME_DIFFERENT_OWNER`), the seat's among them, and
    /// trusts only its own tree (`safe.directory`), as a builder user's global config does.
    /// Host system config cannot weaken that simulated ownership check.
    /// The seat itself still reads its repository as its own.
    fn foreign(mut self) -> Rig {
        let config = self.root.join("builder-gitconfig");
        let builder = self.root.join("builder");
        std::fs::write(
            &config,
            format!("[safe]\n\tdirectory = {}/*\n", builder.display()),
        )
        .unwrap();
        let git = Git {
            program: "git".into(),
            env: vec![
                ("GIT_TEST_ASSUME_DIFFERENT_OWNER".into(), "1".into()),
                ("GIT_CONFIG_GLOBAL".into(), config.into_os_string()),
                ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
            ],
        };
        self.ex = Local::new(builder, BTreeMap::new(), git);
        self
    }

    /// Proof that the seat's repository is foreign to the builder's git: it will not even
    /// run `status` in it.
    fn assert_foreign(&self) {
        let o = Command::new("git")
            .args(["status", "--porcelain"])
            .current_dir(&self.seat)
            .env("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1")
            .env("GIT_CONFIG_GLOBAL", self.root.join("builder-gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_COMMON_DIR")
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(
            !o.status.success() && err.contains("dubious ownership"),
            "status {:?}, uid {}, stderr {err}",
            o.status.code(),
            unsafe { libc::geteuid() }
        );
    }

    /// A bundle of `snap` in a directory of its own, made in a copy of the seat's
    /// repository, so no ref of the seat's own moves.
    fn bundle(&self, snap: &str) -> PathBuf {
        let copy = self.root.join("copy.git");
        git(
            &self.root,
            &[
                "clone",
                "--quiet",
                "--bare",
                self.seat.to_str().unwrap(),
                "copy.git",
            ],
        );
        git(
            &copy,
            &[
                "fetch",
                "--quiet",
                self.seat.join(".git").to_str().unwrap(),
                snap,
            ],
        );
        git(&copy, &["update-ref", "refs/hgl/snapshot", snap]);
        let bundles = self.root.join("bundles");
        std::fs::create_dir(&bundles).unwrap();
        let bundle = bundles.join("snapshot.bundle");
        git(
            &copy,
            &[
                "bundle",
                "create",
                bundle.to_str().unwrap(),
                "refs/hgl/snapshot",
            ],
        );
        bundle
    }

    fn checkout(&self, head: &str, source: Option<&Path>) -> Checkout {
        Checkout {
            author: hgl_ai_config::install::InstallProfile::legacy()
                .builder_git
                .clone(),
            train_base: Vec::new(),
            id: "20261207-120000-000001".into(),
            repo: "demo".into(),
            url: self.origin.display().to_string(),
            head: head.into(),
            base: None,
            issue: 7,
            shell: false,
            slot: Some(
                self.root
                    .join("builder/slots/demo-pr7")
                    .display()
                    .to_string(),
            ),
            worktree: source.map(|p| p.display().to_string()),
        }
    }

    /// The seat's state a worktree build must not change.
    fn seat_state(&self) -> (String, String, String, String, Vec<u8>) {
        (
            git(&self.seat, &["rev-parse", "HEAD"]),
            git(&self.seat, &["for-each-ref"]),
            git(
                &self.seat,
                &["status", "--porcelain=v1", "--untracked-files=all"],
            ),
            git(&self.seat, &["stash", "list"]),
            std::fs::read(self.seat.join(".git/index")).unwrap(),
        )
    }
}

/// Restore write access so the temporary directory can go.
struct Writable(PathBuf);

impl Drop for Writable {
    fn drop(&mut self) {
        let _ = Command::new("chmod")
            .args(["-R", "u+w"])
            .arg(&self.0)
            .status();
    }
}

fn read_only(path: &Path) -> Writable {
    assert!(
        Command::new("chmod")
            .args(["-R", "a-w"])
            .arg(path)
            .status()
            .unwrap()
            .success()
    );
    Writable(path.to_path_buf())
}

/// The commit of a worktree that no branch and no `origin` has is checked out into the
/// change's slot from the seat's git directory, read-only; the seat's HEAD, refs, index,
/// stash, working tree and git directory are as they were.
#[test]
fn an_unpushed_snapshot_is_checked_out_from_a_read_only_git_directory() {
    let rig = Rig::new();
    let snap = snapshot(&rig.seat, &rig.root.join("private-index"));
    let before = rig.seat_state();
    assert!(
        before.2.contains("edit.txt") && before.2.contains("new.txt"),
        "{before:?}"
    );
    let tree_before = fingerprint(&rig.seat);
    let source = rig.seat.join(".git");
    let guard = read_only(&source);
    // The object is on no branch of the seat or of origin.
    assert!(
        !Command::new("git")
            .args(["cat-file", "-e", &snap])
            .current_dir(&rig.origin)
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(git(&rig.seat, &["branch", "--contains", &snap]), "");

    let ws = rig.ex.prepare(&rig.checkout(&snap, Some(&source))).unwrap();
    assert!(ws.slot);
    let src = Path::new(&ws.src);
    assert_eq!(
        std::fs::read_to_string(src.join("edit.txt")).unwrap(),
        "edited, not committed\n"
    );
    assert_eq!(
        std::fs::read_to_string(src.join("new.txt")).unwrap(),
        "new, untracked\n"
    );
    assert_eq!(
        std::fs::read_to_string(src.join("staged.txt")).unwrap(),
        "staged\n"
    );
    assert_eq!(git(src, &["rev-parse", "HEAD"]), snap);
    // Fetched by object name only: no ref, and no FETCH_HEAD line, names it in the clone.
    let clone = rig.root.join("builder/clones/demo");
    let fetched = std::fs::read_to_string(clone.join("FETCH_HEAD")).unwrap_or_default();
    assert!(!fetched.contains(&snap), "{fetched}");
    assert!(!git(&clone, &["for-each-ref"]).contains(&snap));
    assert_eq!(git(&rig.origin, &["for-each-ref"]).lines().count(), 1);
    drop(guard);
    // Before anything else reads the seat: `git status` itself refreshes its index.
    let tree_after = fingerprint(&rig.seat);
    let changed: Vec<_> = tree_before
        .keys()
        .chain(tree_after.keys())
        .filter(|k| tree_before.get(*k) != tree_after.get(*k))
        .collect();
    assert!(changed.is_empty(), "files of the seat changed: {changed:?}");
    assert_eq!(
        rig.seat_state(),
        before,
        "HEAD, refs, status, stash and index"
    );
    rig.ex.cleanup(&ws).unwrap();
}

/// A second snapshot of the same change is checked out over the first in place: a file it
/// did not change keeps its time, so Cargo and CMake rebuild only what changed.
#[test]
fn the_next_snapshot_of_a_change_updates_the_slot_in_place() {
    let rig = Rig::new();
    let first = snapshot(&rig.seat, &rig.root.join("private-index"));
    let source = rig.seat.join(".git");
    let ws = rig
        .ex
        .prepare(&rig.checkout(&first, Some(&source)))
        .unwrap();
    let kept = Path::new(&ws.src).join("keep.txt");
    let kept_time = std::fs::metadata(&kept).unwrap().modified().unwrap();
    rig.ex.cleanup(&ws).unwrap();
    std::fs::write(rig.seat.join("edit.txt"), "edited again\n").unwrap();
    let second = snapshot(&rig.seat, &rig.root.join("private-index"));
    assert_ne!(first, second);
    let ws = rig
        .ex
        .prepare(&rig.checkout(&second, Some(&source)))
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(Path::new(&ws.src).join("edit.txt")).unwrap(),
        "edited again\n"
    );
    assert_eq!(git(Path::new(&ws.src), &["rev-parse", "HEAD"]), second);
    assert_eq!(
        std::fs::metadata(&kept).unwrap().modified().unwrap(),
        kept_time
    );
    rig.ex.cleanup(&ws).unwrap();
}

/// A bundle is read as a file: a builder of another OS user needs no ownership of it, only
/// to read it. Unwritable here, it still gives the commit.
#[test]
fn an_unpushed_snapshot_is_checked_out_from_a_read_only_bundle() {
    let rig = Rig::new();
    let snap = snapshot(&rig.seat, &rig.root.join("private-index"));
    let bundle = rig.bundle(&snap);
    let before = rig.seat_state();
    let guard = read_only(bundle.parent().unwrap());
    let ws = rig.ex.prepare(&rig.checkout(&snap, Some(&bundle))).unwrap();
    assert_eq!(
        std::fs::read_to_string(Path::new(&ws.src).join("new.txt")).unwrap(),
        "new, untracked\n"
    );
    assert_eq!(git(Path::new(&ws.src), &["rev-parse", "HEAD"]), snap);
    drop(guard);
    assert_eq!(rig.seat_state(), before);
    rig.ex.cleanup(&ws).unwrap();
}

/// The builder as a different OS user (hgl-ai#1321): git there sees the seat's repository
/// and the bundle's directory as foreign, and trusts only its own tree. Both transports
/// still give the commit, read-only, and the seat's HEAD, refs, index, stash and files are
/// as they were. (Git's ownership model is simulated; a second real OS user is not.)
#[test]
fn a_builder_of_another_owner_reads_a_snapshot_read_only() {
    let rig = Rig::new().foreign();
    rig.assert_foreign();
    let snap = snapshot(&rig.seat, &rig.root.join("private-index"));
    let bundle = rig.bundle(&snap);
    let before = rig.seat_state();
    let tree_before = fingerprint(&rig.seat);
    let bundles_before = fingerprint(bundle.parent().unwrap());
    let git_dir = rig.seat.join(".git");
    let guards = [read_only(&git_dir), read_only(bundle.parent().unwrap())];
    for source in [&git_dir, &bundle] {
        let ws = rig.ex.prepare(&rig.checkout(&snap, Some(source))).unwrap();
        assert_eq!(
            std::fs::read_to_string(Path::new(&ws.src).join("edit.txt")).unwrap(),
            "edited, not committed\n",
            "{source:?}"
        );
        assert_eq!(git(Path::new(&ws.src), &["rev-parse", "HEAD"]), snap);
        rig.ex.cleanup(&ws).unwrap();
    }
    drop(guards);
    assert_eq!(fingerprint(&rig.seat), tree_before, "files of the seat");
    assert_eq!(fingerprint(bundle.parent().unwrap()), bundles_before);
    assert_eq!(rig.seat_state(), before);
}

/// What a worktree job's source may not be, and what git may not be made to do with it:
/// every refusal is a build that did not run, before anything is fetched or run.
#[test]
fn a_worktree_source_that_cannot_be_trusted_is_not_run() {
    let rig = Rig::new();
    let snap = snapshot(&rig.seat, &rig.root.join("private-index"));
    let pwned = rig.root.join("pwned");
    let not_run = |c: Checkout| match rig.ex.prepare(&c) {
        Err(Prep::NotRun(m)) => m,
        other => panic!("{:?}", other.map(|w| w.src)),
    };
    let with = |s: &str| Checkout {
        worktree: Some(s.to_string()),
        ..rig.checkout(&snap, None)
    };
    // Option injection and git's other transports: never an absolute host path.
    for s in [
        format!("--upload-pack=touch {}", pwned.display()),
        format!("ext::sh -c touch% {}", pwned.display()),
        "file:///etc/passwd".to_string(),
        "relative/.git".to_string(),
        format!("{}/../seat/.git", rig.root.display()),
    ] {
        not_run(with(&s));
    }
    // A link to the seat's repository, at the end of the path and on the way.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink(rig.seat.join(".git"), rig.root.join("link.git")).unwrap();
        symlink(&rig.seat, rig.root.join("via")).unwrap();
        for s in [rig.root.join("link.git"), rig.root.join("via/.git")] {
            let m = not_run(with(&s.display().to_string()));
            assert!(m.contains("link"), "{m}");
        }
    }
    // A repository that does not hold the commit, and a commit nobody has.
    let other = rig.root.join("other");
    git(
        &rig.root,
        &["clone", "--quiet", rig.origin.to_str().unwrap(), "other"],
    );
    let m = not_run(rig.checkout(&snap, Some(&other.join(".git"))));
    assert!(m.contains("is not in its source"), "{m}");
    let m = not_run(rig.checkout(&"0".repeat(40), Some(&rig.seat.join(".git"))));
    assert!(m.contains("is not in its source"), "{m}");
    // Without a worktree source, Git's fetch of the missing commit must fail in prepare.
    let m = not_run(rig.checkout(&snap, None));
    assert!(m.contains("fetching demo (exit "), "{m}");
    assert!(!pwned.exists());
}

fn worktree_fingerprint(dir: &Path) -> BTreeMap<PathBuf, (u64, std::time::SystemTime, Vec<u8>)> {
    fn walk(
        base: &Path,
        dir: &Path,
        out: &mut BTreeMap<PathBuf, (u64, std::time::SystemTime, Vec<u8>)>,
    ) {
        for e in std::fs::read_dir(dir).unwrap() {
            let e = e.unwrap();
            if e.path().parent() == Some(base) && e.file_name() == ".git" {
                continue;
            }
            let m = e.metadata().unwrap();
            let rel = e.path().strip_prefix(base).unwrap().to_path_buf();
            if m.is_dir() {
                walk(base, &e.path(), out);
            } else {
                out.insert(
                    rel,
                    (
                        m.len(),
                        m.modified().unwrap(),
                        std::fs::read(e.path()).unwrap(),
                    ),
                );
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

/// Production staging exports tracked, untracked and staged changes, but no ignored file,
/// without changing the seat's HEAD, refs, real index or working files.
#[test]
fn production_snapshot_stages_the_worktree_without_changing_it() {
    let rig = Rig::new();
    std::fs::write(rig.seat.join(".git/info/exclude"), "ignored\n").unwrap();
    std::fs::write(rig.seat.join("ignored"), "not in the snapshot\n").unwrap();
    let before = rig.seat_state();
    let files_before = worktree_fingerprint(&rig.seat);
    let snapshot = hgl_ai_build::worktree::stage(
        &rig.seat,
        &rig.root.join("work/snapshots"),
        "20261207-120000-abcdef",
    )
    .unwrap();
    assert!(
        !snapshot
            .source
            .parent()
            .unwrap()
            .join(format!(
                ".20261207-120000-abcdef.{}.tmp",
                std::process::id()
            ))
            .exists()
    );
    let ws = rig
        .ex
        .prepare(&rig.checkout(&snapshot.head, Some(&snapshot.source)))
        .unwrap();
    let slot = Path::new(&ws.src);
    assert_eq!(
        std::fs::read_to_string(slot.join("edit.txt")).unwrap(),
        "edited, not committed\n"
    );
    assert_eq!(
        std::fs::read_to_string(slot.join("new.txt")).unwrap(),
        "new, untracked\n"
    );
    assert_eq!(
        std::fs::read_to_string(slot.join("staged.txt")).unwrap(),
        "staged\n"
    );
    assert!(!slot.join("ignored").exists());
    assert_eq!(git(slot, &["rev-parse", "HEAD"]), snapshot.head);
    assert_eq!(git(slot, &["rev-parse", "HEAD^"]), before.0);
    rig.ex.cleanup(&ws).unwrap();
    assert_eq!(rig.seat_state(), before);
    assert_eq!(worktree_fingerprint(&rig.seat), files_before);
}

/// hgl-ai#1662 (BUILD-26): the same worktree on the same HEAD stages as the same commit,
/// whatever the build id, the time or the seat's identity, so a builder admits identical
/// snapshots as one build. Any change to the tested files (an edit, a deletion, a new
/// file) is another commit.
#[test]
fn identical_worktrees_stage_as_one_commit() {
    let rig = Rig::new();
    let work = rig.root.join("work/snapshots");
    let stage = |id: &str| {
        hgl_ai_build::worktree::stage(&rig.seat, &work, id)
            .unwrap()
            .head
    };
    let first = stage("20261211-100000-aaaaaa");
    // Not the clock's time: the same commit in any second.
    assert_eq!(
        git(&rig.seat, &["show", "-s", "--format=%at %ct", &first]),
        "946684800 946684800"
    );
    // Not the seat's identity either.
    git(&rig.seat, &["config", "user.name", "someone-else"]);
    git(&rig.seat, &["config", "user.email", "else@example.invalid"]);
    assert_eq!(first, stage("20261211-100001-bbbbbb"));
    let tree = |c: &str| git(&rig.seat, &["rev-parse", &format!("{c}^{{tree}}")]);
    let mut seen = vec![first.clone()];
    for change in [
        |s: &Path| std::fs::write(s.join("edit.txt"), "edited again\n").unwrap(),
        |s: &Path| std::fs::remove_file(s.join("keep.txt")).unwrap(),
        |s: &Path| std::fs::write(s.join("another.txt"), "new\n").unwrap(),
    ] {
        change(&rig.seat);
        let next = stage(&hgl_ai_proto::build::new_build_id());
        assert!(!seen.contains(&next), "a changed worktree staged as {next}");
        assert!(seen.iter().all(|c| tree(c) != tree(&next)));
        seen.push(next);
    }
}

#[test]
fn a_submitted_snapshot_survives_later_edits_and_cannot_be_replaced() {
    let rig = Rig::new();
    let work = rig.root.join("work");
    let id = "20261211-100000-aaaaaa";
    std::fs::remove_file(rig.seat.join("keep.txt")).unwrap();
    let staged = hgl_ai_build::worktree::stage(&rig.seat, &work, id).unwrap();
    assert_eq!(staged.source_head, git(&rig.seat, &["rev-parse", "HEAD"]));
    std::fs::write(rig.seat.join("new.txt"), "edited after submission").unwrap();
    assert!(hgl_ai_build::worktree::stage(&rig.seat, &work, id).is_err());
    let ws = rig
        .ex
        .prepare(&rig.checkout(&staged.head, Some(&staged.source)))
        .unwrap();
    let src = Path::new(&ws.src);
    assert_eq!(git(src, &["write-tree"]), staged.tree);
    assert!(!src.join("keep.txt").exists());
    assert_eq!(
        std::fs::read_to_string(src.join("new.txt")).unwrap(),
        "new, untracked\n"
    );
    rig.ex.cleanup(&ws).unwrap();
}

/// A clean index and worktree can still be missing the contents of a gitlink.
#[test]
fn a_skipped_nested_submodule_cannot_supply_a_tested_tree() {
    use hgl_ai_build::{Recipe, driver, exec};
    use hgl_ai_proto::build::BuildStatus;
    let rig = Rig::new();
    let add = |cwd: &Path, url: &Path| {
        git(
            cwd,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "--quiet",
                url.to_str().unwrap(),
                "dep",
            ],
        );
    };
    let middle = rig.root.join("middle");
    git(
        &rig.root,
        &["clone", "--quiet", rig.origin.to_str().unwrap(), "middle"],
    );
    add(&middle, &rig.origin);
    git(
        &middle,
        &[
            "config",
            "-f",
            ".gitmodules",
            "submodule.dep.update",
            "none",
        ],
    );
    git(
        &middle,
        &["commit", "--quiet", "-am", "skip nested dependency"],
    );
    add(&rig.seat, &middle);
    git(&rig.seat, &["add", "-A"]);
    git(&rig.seat, &["commit", "--quiet", "-m", "pinned dependency"]);
    let src = rig.seat.display().to_string();
    let ws = exec::Workspace {
        src,
        build: rig.root.join("build").display().to_string(),
        tmp: rig.root.join("tmp").display().to_string(),
        job: None,
        clone: None,
        base_sha: None,
        slot: false,
    };
    let meta = driver::Meta {
        repo: "demo".into(),
        builder_job: true,
        head: Some(git(&rig.seat, &["rev-parse", "HEAD"])),
        ..Default::default()
    };
    let opts = driver::Options {
        log_dir: rig.root.join("logs"),
        ..Default::default()
    };
    let recipe = Recipe::parse("repo='demo'\n[[step]]\nname='check'\nrun='true'\n").unwrap();
    let run = || {
        driver::drive(
            &rig.ex,
            &ws,
            &recipe,
            &meta,
            &opts,
            &exec::Cancel::default(),
            &mut |_| {},
        )
        .summary
    };
    assert!(
        git(
            &rig.seat,
            &["status", "--porcelain", "--ignore-submodules=none"]
        )
        .is_empty()
    );
    assert!(
        git(&rig.seat, &["submodule", "status", "--recursive"])
            .lines()
            .any(|l| l.starts_with('-'))
    );
    let missing = run();
    assert_eq!(missing.status, BuildStatus::NotRun, "{missing:?}");
    assert!(missing.tree.is_none());
    assert!(
        missing
            .reason
            .unwrap()
            .contains("verify the prepared checkout")
    );
}

#[test]
fn a_dirty_or_locally_advanced_submodule_is_refused() {
    let rig = Rig::new();
    let work = rig.root.join("work");
    let stage =
        || hgl_ai_build::worktree::stage(&rig.seat, &work, &hgl_ai_proto::build::new_build_id());
    git(
        &rig.seat,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "--quiet",
            rig.origin.to_str().unwrap(),
            "dep",
        ],
    );
    git(
        &rig.seat,
        &["commit", "--quiet", "-m", "a pinned submodule"],
    );
    stage().unwrap();
    let dep = rig.seat.join("dep");
    git(&rig.seat, &["config", "submodule.dep.ignore", "all"]);
    std::fs::write(dep.join("extra"), "untracked").unwrap();
    assert!(stage().unwrap_err().contains("submodule"));
    git(&dep, &["add", "extra"]);
    git(&dep, &["commit", "--quiet", "-m", "unpublished pin"]);
    assert!(stage().unwrap_err().contains("submodule"));
    std::fs::remove_dir_all(&dep).unwrap();
    assert!(stage().unwrap_err().contains("submodule"));
    std::fs::write(&dep, "a file instead").unwrap();
    assert!(stage().unwrap_err().contains("submodule"));
}

/// The required two-effective-UID acceptance (hgl-ai#1322), in the user namespace made by
/// `two_uid_namespace.rs`: seat 1000 stages under umask 077, builder 1001 fetches read-only,
/// and the still-running seat then proves its HEAD, refs, index and files are unchanged.
#[test]
fn separate_builder_user_fetches_seat_snapshot_read_only() {
    use std::io::{BufRead as _, Read as _, Write as _};
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

    const ROLE: &str = "HGL_TEST_TWO_UID_ROLE";
    const ROOT: &str = "HGL_TEST_TWO_UID_ROOT";
    const HEAD: &str = "HGL_TEST_TWO_UID_HEAD";
    let name = "separate_builder_user_fetches_seat_snapshot_read_only";
    let role = std::env::var(ROLE).unwrap_or_default();
    if role == "builder" {
        let root = PathBuf::from(std::env::var_os(ROOT).unwrap());
        let head = std::env::var(HEAD).unwrap();
        let source = root.join("work/snapshots/20261207-120000-abcdef.bundle");
        let ex = Local::new(root.join("builder-user"), BTreeMap::new(), Git::default());
        let checkout = Checkout {
            author: hgl_ai_config::install::InstallProfile::legacy()
                .builder_git
                .clone(),
            train_base: Vec::new(),
            id: "20261207-120000-abcdef".into(),
            repo: "demo".into(),
            url: root.join("origin.git").display().to_string(),
            head: head.clone(),
            base: None,
            issue: 7,
            shell: false,
            slot: Some(root.join("builder-slot").display().to_string()),
            worktree: Some(source.display().to_string()),
        };
        let ws = ex.prepare(&checkout).unwrap();
        let slot = Path::new(&ws.src);
        assert_eq!(
            std::fs::read_to_string(slot.join("edit.txt")).unwrap(),
            "edited, not committed\n"
        );
        assert_eq!(
            std::fs::read_to_string(slot.join("new.txt")).unwrap(),
            "new, untracked\n"
        );
        assert_eq!(git(slot, &["rev-parse", "HEAD"]), head);
        let error = std::fs::OpenOptions::new()
            .append(true)
            .open(&source)
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        ex.cleanup(&ws).unwrap();
        std::fs::write(root.join("builder-ok"), std::process::id().to_string()).unwrap();
        println!("builder uid 1001: fetch passed; direct write denied");
        return;
    }
    if role == "seat" {
        let root = PathBuf::from(std::env::var_os(ROOT).unwrap());
        let rig = Rig::at(root);
        let before = rig.seat_state();
        let files_before = worktree_fingerprint(&rig.seat);
        // SAFETY: this dedicated subprocess changes only its own umask.
        unsafe { libc::umask(0o077) };
        let snapshot = hgl_ai_build::worktree::stage(
            &rig.seat,
            &rig.root.join("work/snapshots"),
            "20261207-120000-abcdef",
        )
        .unwrap();
        assert_eq!(
            std::fs::metadata(&snapshot.source).unwrap().mode() & 0o777,
            0o444
        );
        assert_eq!(
            std::fs::metadata(rig.root.join("work")).unwrap().mode() & 0o777,
            0o755
        );
        println!("snapshot={}", snapshot.head);
        std::io::stdout().flush().unwrap();
        let mut go = [0];
        std::io::stdin().read_exact(&mut go).unwrap();
        assert_eq!(rig.seat_state(), before, "HEAD, refs, status, stash, index");
        assert_eq!(worktree_fingerprint(&rig.seat), files_before);
        let second = hgl_ai_build::worktree::stage(
            &rig.seat,
            &rig.root.join("work/snapshots"),
            "20261207-120000-abcdee",
        )
        .unwrap();
        assert_eq!(
            std::fs::metadata(second.source).unwrap().mode() & 0o777,
            0o444
        );
        println!(
            "seat uid 1000: existing foreign-owned snapshot root accepted; HEAD, refs, index and working files unchanged"
        );
        return;
    }
    if std::env::var_os("HGL_TEST_TWO_UID").is_none() {
        eprintln!("skipped: the isolated two-UID case is `--test two_uid_namespace -- --ignored`");
        return;
    }
    assert_eq!(unsafe { libc::geteuid() }, 0, "the namespace maps root");
    let tmp = tempfile::tempdir().unwrap();
    std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
    let root = tmp.path().join("case");
    std::fs::create_dir(&root).unwrap();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o777)).unwrap();
    assert!(
        !root.join("work").exists(),
        "production creates the absent work root"
    );
    let test = std::env::current_exe().unwrap();
    let command = |role: &str, uid: u32| {
        let mut c = Command::new("chroot");
        c.arg(format!("--userspec={uid}:{uid}"))
            .arg("/")
            .arg(&test)
            .args(["--exact", name, "--nocapture"])
            .env(ROLE, role)
            .env(ROOT, &root)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        c
    };
    let mut seat = command("seat", 1000).spawn().unwrap();
    let mut stdout = std::io::BufReader::new(seat.stdout.take().unwrap());
    let snapshot = loop {
        let mut line = String::new();
        let bytes = stdout.read_line(&mut line).unwrap();
        if let Some(snapshot) = line.strip_prefix("snapshot=").map(str::trim) {
            break snapshot.to_string();
        }
        if bytes == 0 {
            drop(seat.stdin.take());
            let output = seat.wait_with_output().unwrap();
            panic!(
                "seat failed before staging: {line}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    };
    let source = root.join("work/snapshots/20261207-120000-abcdef.bundle");
    assert_eq!(std::fs::metadata(&source).unwrap().uid(), 1000);

    let mut builder = command("builder", 1001);
    builder.env(HEAD, &snapshot);
    let built = builder.output().unwrap();
    let chowned = Command::new("chown")
        .args(["0:0"])
        .arg(root.join("work/snapshots"))
        .status()
        .unwrap();
    assert!(chowned.success());
    seat.stdin.as_mut().unwrap().write_all(b"go").unwrap();
    let seated = seat.wait_with_output().unwrap();
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    assert!(
        seated.status.success(),
        "{}",
        String::from_utf8_lossy(&seated.stderr)
    );
    assert_eq!(
        std::fs::metadata(root.join("builder-ok")).unwrap().uid(),
        1001
    );
    println!("two distinct unprivileged effective UIDs: seat 1000, builder 1001");
}
