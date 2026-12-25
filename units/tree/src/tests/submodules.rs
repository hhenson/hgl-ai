//! The removal of v2's trees, whose submodules a build filled (hgl-ai#4597).
use super::*;

/// A pushed tree of w1 with the submodule `lib` at `sub`, filled by Git alone.
fn filled(e: &Env, issue: u64) -> (PathBuf, PathBuf) {
    filled_at(e, issue, "sub")
}
fn filled_at(e: &Env, issue: u64, path: &str) -> (PathBuf, PathBuf) {
    let config = "[protocol \"file\"]\n\tallow = always\n";
    std::fs::write(e.root.join("gitconfig"), config).unwrap();
    if !e.root.join("lib.git").exists() {
        remote(&e.git, &e.root, "lib");
        let url = e.root.join("lib.git").display().to_string();
        e.git
            .run(
                &e.seed,
                ["submodule", "add", "--quiet", "--name", "lib", &url, path],
            )
            .unwrap();
        commit(&e.git, &e.seed, "pinned", "pinned", "pins");
        e.git.run(&e.seed, ["push", "origin", "main"]).unwrap();
    }
    let (dir, _) = pushed_tree(e, issue);
    e.git
        .run(&dir.join("src"), ["submodule", "update", "--init"])
        .unwrap();
    let sub = dir.join("src").join(path);
    assert!(sub.join("README").is_file());
    (dir, sub)
}

/// PROTO-25: the clean removal never forces Git, and Git keeps every tree with submodules.
#[test]
fn a_clean_legacy_removal_leaves_a_tree_with_submodules() {
    let e = env();
    let (dir, sub) = filled(&e, 1);
    let listed = read_task(&dir).unwrap();
    let kept = |why: &str| {
        let r = e.trees.remove_if_clean(&dir, &listed).unwrap();
        assert!(matches!(&r, Clean::Kept(k) if k.contains(why)), "{r:?}");
        assert_eq!(read_task(&dir).unwrap(), listed);
    };
    std::fs::write(sub.join("draft"), "draft").unwrap();
    kept("submodule sub: untracked draft");
    std::fs::remove_file(sub.join("draft")).unwrap();
    kept("git worktree remove refused");
    assert!(sub.join("README").is_file());
}

#[test]
fn a_forced_legacy_removal_keeps_work_in_a_submodule() {
    let e = env();
    let (dir, sub) = filled(&e, 2);
    let remove = || e.trees.remove(&seat("w1"), &task(2), false);
    std::fs::write(sub.join("README"), "edit").unwrap();
    let why = remove().unwrap_err().to_string();
    assert!(why.contains("submodule sub: uncommitted changes"), "{why}");
    e.git.run(&sub, ["checkout", "README"]).unwrap();
    let pin = e.git.run(&sub, ["rev-parse", "HEAD"]).unwrap();
    commit(&e.git, &sub, "mine", "mine", "mine");
    let why = remove().unwrap_err().to_string();
    assert!(why.contains("commit in submodule lib"), "{why}");
    assert!(sub.join("mine").is_file() && dir.join(TASK_FILE).is_file());
    e.git
        .run(&sub, ["push", "origin", "HEAD:refs/heads/mine"])
        .unwrap();
    let why = remove().unwrap_err().to_string();
    assert!(why.contains("stands at another commit"), "{why}");
    e.git.run(&sub, ["checkout", pin.trim()]).unwrap();
    remove().unwrap().unwrap();
    assert!(!dir.exists());
}

/// Review of #4685: the present commit has no such submodule, and ignores its directory.
#[test]
fn a_forced_legacy_removal_finds_an_ignored_checkout() {
    let e = env();
    let (dir, sub) = filled(&e, 3);
    let src = dir.join("src");
    e.git
        .run(&src, ["rm", "--quiet", "--cached", "sub"])
        .unwrap();
    std::fs::write(src.join(".gitignore"), "/sub/\n").unwrap();
    e.git.run(&src, ["add", ".gitignore"]).unwrap();
    commit(&e.git, &src, "dropped", "dropped", "dropped");
    std::fs::write(sub.join("README"), "edit").unwrap();
    let remove = || e.trees.remove(&seat("w1"), &task(3), false);
    let why = remove().unwrap_err().to_string();
    assert!(why.contains("ignored sub/ is not build output"), "{why}");
    e.git
        .run(&sub, ["update-index", "--assume-unchanged", "README"])
        .unwrap();
    assert!(remove().is_err());
    e.git
        .run(&sub, ["update-index", "--no-assume-unchanged", "README"])
        .unwrap();
    e.git.run(&sub, ["add", "README"]).unwrap();
    std::fs::remove_dir_all(&sub).unwrap();
    let why = remove().unwrap_err().to_string();
    assert!(why.contains("edit in submodule lib"), "{why}");
}

/// r31 on #4685, P1: the ignored directory of a dropped submodule, by the state of its
/// `.git`. The parent's status judges it, whatever the submodule was called.
#[test]
fn a_forced_legacy_removal_keeps_an_ignored_checkout_that_it_cannot_read() {
    use std::os::unix::fs::PermissionsExt as _;
    let e = env();
    let states = [
        "missing",
        "broken",
        "unreadable",
        "directory",
        "link",
        "deinit",
    ];
    for (issue, state) in (4..).zip(states) {
        let (dir, sub) = filled(&e, issue);
        let src = dir.join("src");
        e.git
            .run(&src, ["rm", "--quiet", "--cached", "sub"])
            .unwrap();
        std::fs::write(src.join(".gitignore"), "/sub/\n").unwrap();
        e.git.run(&src, ["add", ".gitignore"]).unwrap();
        commit(&e.git, &src, "dropped", "dropped", "dropped");
        std::fs::write(sub.join("README"), "edit").unwrap();
        let link = sub.join(".git");
        let module = git_dir(&sub).unwrap();
        match state {
            "missing" => std::fs::remove_file(&link).unwrap(),
            "broken" => std::fs::write(&link, "gitdir").unwrap(),
            "unreadable" => {
                let none = std::fs::Permissions::from_mode(0o000);
                std::fs::set_permissions(&link, none).unwrap();
            }
            "directory" => {
                std::fs::remove_file(&link).unwrap();
                e.git.run(&sub, ["init", "--quiet"]).unwrap();
            }
            "link" => {
                std::fs::remove_file(&link).unwrap();
                std::os::unix::fs::symlink(&module, &link).unwrap();
            }
            _ => {
                // As `git submodule deinit` leaves the repository.
                let unset = ["config", "--file", "config", "--unset", "core.worktree"];
                e.git.run(&module, unset).unwrap();
                std::fs::remove_file(&link).unwrap();
            }
        }
        let remove = || e.trees.remove(&seat("w1"), &task(issue), false);
        let why = remove().unwrap_err().to_string();
        assert!(why.contains("the tree is kept"), "{state}: {why}");
        assert_eq!(
            std::fs::read_to_string(sub.join("README")).unwrap(),
            "edit",
            "{state}"
        );
        assert!(dir.join(TASK_FILE).is_file());
        std::fs::remove_dir_all(&sub).unwrap();
        remove().unwrap().unwrap();
        assert!(!dir.exists(), "{state}");
    }
}

/// Ruling on #4685: a repository that lost its `HEAD` is not passed over.
#[test]
fn a_forced_legacy_removal_keeps_a_broken_repository() {
    let e = env();
    let (dir, sub) = filled(&e, 21);
    let module = git_dir(&sub).unwrap().canonicalize().unwrap();
    let head = module.join("HEAD");
    std::fs::remove_dir_all(&sub).unwrap();
    let text = std::fs::read_to_string(&head).unwrap();
    std::fs::remove_file(&head).unwrap();
    // A further `HEAD` in it would look like a repository.
    for inner in ["logs", "refs/remotes"] {
        std::fs::remove_dir_all(module.join(inner)).unwrap();
    }
    let remove = || e.trees.remove(&seat("w1"), &task(21), false);
    let why = remove().unwrap_err().to_string();
    assert!(why.contains("submodule lib/"), "{why}");
    assert!(dir.join(TASK_FILE).is_file() && head.with_file_name("config").is_file());
    std::fs::write(&head, text).unwrap();
    remove().unwrap().unwrap();
    assert!(!dir.exists());
}

/// A build's own clones are its output, also in a tree with submodules.
#[test]
fn a_repository_in_build_output_keeps_no_legacy_tree() {
    let e = env();
    let (dir, _) = filled(&e, 20);
    let src = dir.join("src");
    std::fs::write(src.join(".gitignore"), "/build/\n").unwrap();
    std::fs::write(src.join("CMakeLists.txt"), "").unwrap();
    let fetched = src.join("build/_deps/lib-src");
    std::fs::create_dir_all(&fetched).unwrap();
    e.git.run(&fetched, ["init", "--quiet"]).unwrap();
    e.trees
        .remove(&seat("w1"), &task(20), false)
        .unwrap()
        .unwrap();
    assert!(!dir.exists());
}

/// r31 on #4685, P1: Git quotes such a path where it is not read with `-z`. The case of
/// the same name in `tests/integration/submodules.rs` has v3's removals.
#[test]
fn no_legacy_removal_loses_an_edit_below_a_path_that_git_quotes() {
    let e = env();
    let path = "sub\"one\n\ttwo é";
    let (dir, sub) = filled_at(&e, 22, path);
    let src = dir.join("src");
    let listed = read_task(&dir).unwrap();
    let kept = |why: &str| {
        let error = e.trees.remove(&seat("w1"), &task(22), false).unwrap_err();
        assert!(error.to_string().contains(why), "{error}");
        let r = e.trees.remove_if_clean(&dir, &listed).unwrap();
        assert!(matches!(&r, Clean::Kept(k) if k.contains(why)), "{r:?}");
        assert_eq!(std::fs::read_to_string(sub.join("README")).unwrap(), "edit");
    };
    std::fs::write(sub.join("README"), "edit").unwrap();
    kept("uncommitted changes");
    e.git
        .run(&src, ["rm", "--quiet", "--cached", path])
        .unwrap();
    commit(&e.git, &src, "dropped", "dropped", "dropped");
    e.git.run(&src, ["push", "origin", "HEAD"]).unwrap();
    kept(&format!("untracked {path}/"));
    // Beside an edit that the patch can hold.
    std::fs::write(src.join("README"), "ours").unwrap();
    let error = e.trees.remove(&seat("w1"), &task(22), false).unwrap_err();
    assert!(error.to_string().contains("untracked sub"), "{error}");
    // An ordinary file of such a name goes into it.
    std::fs::remove_dir_all(&sub).unwrap();
    std::fs::write(&sub, "saved text").unwrap();
    let gone = e.trees.remove(&seat("w1"), &task(22), false);
    let patch = std::fs::read_to_string(gone.unwrap().unwrap().salvage.unwrap()).unwrap();
    assert!(patch.contains("+saved text") && patch.contains("+ours"));
}
