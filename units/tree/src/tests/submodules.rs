//! The removal of v2's trees, whose submodules a build filled (hgl-ai#4597).
use super::*;

/// A pushed tree of w1 with the submodule `sub`, filled by Git alone.
fn filled(e: &Env, issue: u64) -> (PathBuf, PathBuf) {
    let config = "[protocol \"file\"]\n\tallow = always\n";
    std::fs::write(e.root.join("gitconfig"), config).unwrap();
    if !e.root.join("lib.git").exists() {
        remote(&e.git, &e.root, "lib");
        let url = e.root.join("lib.git").display().to_string();
        e.git
            .run(&e.seed, ["submodule", "add", "--quiet", &url, "sub"])
            .unwrap();
        commit(&e.git, &e.seed, "pinned", "pinned", "pins");
        e.git.run(&e.seed, ["push", "origin", "main"]).unwrap();
    }
    let (dir, _) = pushed_tree(e, issue);
    e.git
        .run(&dir.join("src"), ["submodule", "update", "--init"])
        .unwrap();
    let sub = dir.join("src/sub");
    assert!(sub.join("README").is_file());
    (dir, sub)
}

#[test]
fn a_clean_legacy_tree_with_submodules_is_removed() {
    let e = env();
    let (dir, sub) = filled(&e, 1);
    let listed = read_task(&dir).unwrap();
    let kept = |why: &str| {
        let r = e.trees.remove_if_clean(&dir, &listed).unwrap();
        assert!(matches!(&r, Clean::Kept(k) if k.contains(why)), "{r:?}");
    };
    std::fs::write(sub.join("draft"), "draft").unwrap();
    kept("submodule sub: untracked draft");
    std::fs::remove_file(sub.join("draft")).unwrap();
    e.git.run(&sub, ["checkout", "-b", "mine"]).unwrap();
    commit(&e.git, &sub, "mine", "mine", "mine");
    kept("unpushed commit in submodule sub");
    e.git.run(&sub, ["push", "origin", "mine"]).unwrap();
    e.git.run(&sub, ["checkout", "main"]).unwrap();
    let Clean::Removed(_, record) = e.trees.remove_if_clean(&dir, &listed).unwrap() else {
        panic!("a clean tree was kept");
    };
    assert_eq!(e.trees.finish_removal(&dir, &record).unwrap(), None);
    assert!(!dir.exists());
}

#[test]
fn a_forced_legacy_removal_keeps_work_in_a_submodule() {
    let e = env();
    let (dir, sub) = filled(&e, 2);
    let remove = || e.trees.remove(&seat("w1"), &task(2), false);
    std::fs::write(sub.join("README"), "edit").unwrap();
    let why = remove().unwrap_err().to_string();
    assert!(why.contains("work in submodule sub"), "{why}");
    e.git.run(&sub, ["checkout", "README"]).unwrap();
    commit(&e.git, &sub, "mine", "mine", "mine");
    assert!(remove().is_err());
    assert!(sub.join("mine").is_file() && dir.join(TASK_FILE).is_file());
    e.git
        .run(&sub, ["push", "origin", "HEAD:refs/heads/mine"])
        .unwrap();
    remove().unwrap().unwrap();
    assert!(!dir.exists());
}
