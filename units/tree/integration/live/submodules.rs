//! The submodules of every checkout (hgl-ai#4597): `demo` has `core` at `spec/core`, and
//! `core` has `deep` at `spec/deep`.
use super::*;

const CORE: &str = "spec/core";
const DEEP: &str = "spec/core/spec/deep";

fn update(f: &Fixture, repo: &Path, path: &str, commit: &str) -> String {
    let at = repo.join(path);
    f.git.run(&at, ["fetch", "origin"]).unwrap();
    f.git.run(&at, ["checkout", "--detach", commit]).unwrap();
    f.git.run(repo, ["add", path]).unwrap();
    record(f, repo)
}
fn record(f: &Fixture, repo: &Path) -> String {
    let mut args = testing::IDENTITY.to_vec();
    args.extend(["commit", "--quiet", "-m", "pins"]);
    f.git.run(repo, args).unwrap();
    rev(f, repo, "HEAD")
}
fn add(f: &Fixture, repo: &Path, name: &str, path: &str) -> String {
    let url = f.root.join(format!("{name}.git"));
    f.git
        .run(
            repo,
            ["submodule", "add", "--quiet", url.to_str().unwrap(), path],
        )
        .unwrap();
    record(f, repo)
}
fn rev(f: &Fixture, repo: &Path, name: &str) -> String {
    f.git
        .run(repo, ["rev-parse", name])
        .unwrap()
        .trim()
        .to_owned()
}
fn push(f: &Fixture, repo: &Path, branch: &str) {
    let to = format!("HEAD:refs/heads/{branch}");
    f.git.run(repo, ["push", "--force", "origin", &to]).unwrap();
}

struct World {
    f: Fixture,
    core: PathBuf,
    deep: PathBuf,
}
/// `base` is on main with both submodules, `head` on the branch `topic` from it.
fn world() -> World {
    let mut f = Fixture::new();
    fs::write(
        f.root.join("gitconfig"),
        "[protocol \"file\"]\n\tallow = always\n",
    )
    .unwrap();
    let (_, deep) = testing::remote(&f.git, &f.root, "deep");
    let (_, core) = testing::remote(&f.git, &f.root, "core");
    add(&f, &core, "deep", "spec/deep");
    push(&f, &core, "main");
    let seed = f.seed.clone();
    f.base = add(&f, &seed, "core", CORE);
    push(&f, &seed, "main");
    f.git.run(&seed, ["checkout", "-B", "topic"]).unwrap();
    f.head = commit(&f.git, &seed, "topic", "here", "topic");
    push(&f, &seed, "topic");
    f.git.run(&seed, ["checkout", "main"]).unwrap();
    f.base = commit(&f.git, &seed, "base", "again", "base");
    push(&f, &seed, "main");
    World { f, core, deep }
}
impl World {
    /// A commit of `core` that has a new commit of `deep`; both are on their forge.
    fn next_core(&self) -> String {
        commit(&self.f.git, &self.deep, "next", "deep", "next");
        push(&self.f, &self.deep, "main");
        let deep = rev(&self.f, &self.deep, "HEAD");
        let core = update(&self.f, &self.core, "spec/deep", &deep);
        push(&self.f, &self.core, "main");
        core
    }
    /// A further commit of `core` alone.
    fn next_core_again(&self) -> String {
        let n = rev(&self.f, &self.core, "HEAD");
        let core = commit(&self.f.git, &self.core, "again", &n, "again");
        push(&self.f, &self.core, "main");
        core
    }
    /// A commit on `branch` of `demo` with `core` at `pin`.
    fn pin(&self, branch: &str, pin: &str) -> String {
        let seed = &self.f.seed;
        self.f.git.run(seed, ["checkout", branch]).unwrap();
        self.f
            .git
            .run(seed, ["submodule", "update", "--init"])
            .unwrap();
        let head = update(&self.f, seed, CORE, pin);
        push(&self.f, seed, branch);
        head
    }
    /// The builder's proof of a checkout (`verify_input`).
    fn proved(&self, dir: &Path) {
        let src = dir.join("src");
        let status = ["status", "--porcelain", "--ignore-submodules=none"];
        assert_eq!(self.f.git.run(&src, status).unwrap(), "");
        let held = self.f.git.run(&src, ["submodule", "status", "--recursive"]);
        let held = held.unwrap();
        assert!(held.lines().all(|l| l.starts_with(' ')), "{held}");
        assert_eq!(held.lines().count(), 2, "{held}");
        assert!(src.join(DEEP).join("README").is_file());
    }
    fn at(&self, dir: &Path, path: &str) -> String {
        rev(&self.f, &dir.join("src").join(path), "HEAD")
    }
    fn error(&self, args: &[&str], request: Value, code: &str) -> String {
        let (exit, v) = self.f.call(args, request);
        assert_eq!((exit, &v["code"]), (1, &json!(code)), "{v}");
        v["error"].as_str().unwrap().to_owned()
    }
    fn hide(&self, repo: &str) {
        let from = self.f.root.join(format!("{repo}.git"));
        fs::rename(from, self.f.root.join("hidden")).unwrap();
    }
    fn show(&self, repo: &str) {
        let to = self.f.root.join(format!("{repo}.git"));
        fs::rename(self.f.root.join("hidden"), to).unwrap();
    }
}

fn main_tree() -> Value {
    json!({"kind":"main","repo":"demo","user":build()})
}
fn review(at: &str) -> Value {
    json!({"task":task(),"user":turn("review"),"at":at})
}

#[test]
fn every_checkout_has_its_submodules() {
    let w = world();
    let f = &w.f;
    w.proved(&dir(&f.ok(&["make"], review(&f.head))));
    f.free(KEY, turn("review"));
    w.proved(&dir(&f.ok(&["make"], make())));
    f.free(KEY, turn("impl"));
    w.proved(&dir(&f.ok(&["make"], {
        let mut next = make();
        next["user"] = build();
        next
    })));
    f.free(KEY, build());
    w.proved(&dir(&f.ok(&["copy"], copy("debug", &f.head))));
    let mut replay = copy("test", &f.head);
    replay.as_object_mut().unwrap().remove("at");
    replay["merge"] = f.merge();
    replay["from_build"] = ID.into();
    w.proved(&dir(&f.ok(&["copy"], replay)));
    w.proved(&dir(&f.ok(&["copy"], f.gate())));
    w.proved(&dir(&f.ok(&["make"], main_tree())));
}

#[test]
fn a_train_copy_checks_cleanliness_after_resetting_its_submodules() {
    let w = world();
    let f = &w.f;
    let gate = dir(&f.ok(&["copy"], f.gate()));
    fs::write(gate.join("src").join(DEEP).join("README"), "edit").unwrap();
    f.free(&format!("{KEY}=gate"), build());

    let mut ask = f.gate();
    ask["merge"]["head"] = staged(f).into();
    let made = f.ok(&["copy"], ask);
    assert_eq!(made["reused"], true);
    w.proved(&gate);
}

#[test]
fn a_tree_used_again_follows_the_pins_of_its_commit() {
    let w = world();
    let f = &w.f;
    let key = format!("{KEY}=debug");
    let first = dir(&f.ok(&["copy"], copy("debug", &f.head)));
    let before = w.at(&first, CORE);
    f.free(&key, turn("debug"));
    let next = w.next_core();
    let head = w.pin("topic", &next);
    f.ok(&["copy"], copy("debug", &head));
    assert_eq!(w.at(&first, CORE), next);
    w.proved(&first);
    f.free(&key, turn("debug"));
    // A commit that has no submodule, then back.
    f.git.run(&f.seed, ["checkout", "topic"]).unwrap();
    f.git.run(&f.seed, ["rm", "--quiet", CORE]).unwrap();
    let bare = record(f, &f.seed);
    push(f, &f.seed, "topic");
    f.ok(&["copy"], copy("debug", &bare));
    assert!(!first.join("src").join(CORE).exists());
    f.free(&key, turn("debug"));
    f.ok(&["copy"], copy("debug", &f.head));
    assert_eq!(w.at(&first, CORE), before);
    w.proved(&first);

    // The gate's leftovers in a submodule go, as in the tree itself.
    let gate = dir(&f.ok(&["copy"], f.gate()));
    fs::write(gate.join("src").join(CORE).join("README"), "edit").unwrap();
    fs::write(gate.join("src").join(DEEP).join("new"), "new").unwrap();
    f.free(&format!("{KEY}=gate"), build());
    f.ok(&["copy"], f.gate());
    w.proved(&gate);

    let main = dir(&f.ok(&["make"], main_tree()));
    f.free("host-a=demo", build());
    w.pin("main", &next);
    f.ok(&["make"], main_tree());
    assert_eq!(w.at(&main, CORE), next);
    w.proved(&main);
}

#[test]
fn a_changed_address_is_followed() {
    let w = world();
    let f = &w.f;
    f.ok(&["copy"], copy("debug", &f.head));
    f.free(&format!("{KEY}=debug"), turn("debug"));
    fs::rename(f.root.join("core.git"), f.root.join("moved.git")).unwrap();
    let moved = f.root.join("moved.git");
    f.git
        .run(
            &w.core,
            ["remote", "set-url", "origin", moved.to_str().unwrap()],
        )
        .unwrap();
    let next = w.next_core();
    f.git.run(&f.seed, ["checkout", "topic"]).unwrap();
    let args = ["submodule", "set-url", CORE, moved.to_str().unwrap()];
    f.git.run(&f.seed, args).unwrap();
    f.git.run(&f.seed, ["add", ".gitmodules"]).unwrap();
    let head = w.pin("topic", &next);
    let again = dir(&f.ok(&["copy"], copy("debug", &head)));
    assert_eq!(w.at(&again, CORE), next);
    w.proved(&again);
}

#[test]
fn a_worker_keeps_its_change_in_a_submodule() {
    let w = world();
    let f = &w.f;
    let tree = f.topic();
    let core = tree.join("src").join(CORE);
    let mut again = make();
    again["create"]["branch"] = "topic".into();
    // Clean at the pin: it follows the pushed branch.
    let next = w.next_core();
    w.pin("topic", &next);
    f.ok(&["make"], again.clone());
    assert_eq!(w.at(&tree, CORE), next);
    w.proved(&tree);
    // An edit stays, and stops only a push that changes the same submodule.
    fs::write(core.join("README"), "mine").unwrap();
    f.ok(&["make"], again.clone());
    assert_eq!(fs::read_to_string(core.join("README")).unwrap(), "mine");
    let later = w.next_core_again();
    w.pin("topic", &later);
    let why = w.error(&["make"], again.clone(), "not-clean");
    assert!(why.contains("uncommitted changes"), "{why}");
    assert_eq!(fs::read_to_string(core.join("README")).unwrap(), "mine");
    f.git.run(&core, ["checkout", "README"]).unwrap();
    f.ok(&["make"], again.clone());
    assert_eq!(w.at(&tree, CORE), later);
    // So does a commit that no pin names yet.
    let mine = commit(&f.git, &core, "mine", "mine", "mine");
    f.ok(&["make"], again.clone());
    assert_eq!(w.at(&tree, CORE), mine);
    // A build takes no tree with such a change.
    f.free(KEY, turn("impl"));
    again["user"] = build();
    let why = w.error(&["make"], again, "not-clean");
    assert!(why.contains("submodule spec/core"), "{why}");
    assert_eq!(w.at(&tree, CORE), mine);
}

#[test]
fn a_failed_fetch_names_the_submodule_and_a_retry_finishes() {
    let w = world();
    let f = &w.f;
    let debug = || copy("debug", &f.head);
    for (repo, path) in [("core", CORE), ("deep", DEEP)] {
        w.hide(repo);
        for request in [debug(), debug()] {
            let why = w.error(&["copy"], request, "tree");
            assert!(why.contains(&format!("submodule {path}: ")), "{why}");
        }
        w.show(repo);
    }
    let tree = dir(&f.ok(&["copy"], debug()));
    w.proved(&tree);
    f.free(&format!("{KEY}=debug"), turn("debug"));

    // The commit moved, and its submodule could not follow.
    let next = w.next_core();
    let head = w.pin("topic", &next);
    w.hide("core");
    let why = w.error(&["copy"], copy("debug", &head), "tree");
    assert!(why.contains("submodule spec/core: "), "{why}");
    w.show("core");
    f.ok(&["copy"], copy("debug", &head));
    assert_eq!(w.at(&tree, CORE), next);
    w.proved(&tree);

    // A worker's branch went on while its submodule could not.
    let worker = f.topic();
    let mut again = make();
    again["create"]["branch"] = "topic".into();
    let later = w.next_core_again();
    w.pin("topic", &later);
    w.hide("core");
    w.error(&["make"], again.clone(), "tree");
    w.show("core");
    let last = w.next_core_again();
    w.pin("topic", &last);
    f.ok(&["make"], again);
    assert_eq!(w.at(&worker, CORE), last);
    w.proved(&worker);
}

/// A program killed in the first clone leaves its marker and a repository of any state.
#[test]
fn a_first_fill_that_stopped_is_made_again() {
    let w = world();
    let f = &w.f;
    let tree = dir(&f.ok(&["make"], make()));
    let src = tree.join("src");
    let home = f.git.run(&src, ["rev-parse", "--absolute-git-dir"]);
    let home = PathBuf::from(home.unwrap().trim());
    let module = home.join("modules").join(CORE);
    fs::write(
        home.join("hgl-ai-filling.json"),
        json!({"path":CORE,"name":CORE}).to_string(),
    )
    .unwrap();
    fs::remove_file(module.join("config")).unwrap();
    fs::remove_dir_all(module.join("objects")).unwrap();
    fs::remove_file(module.join("index")).unwrap();
    f.ok(&["make"], make());
    w.proved(&tree);
    assert!(!home.join("hgl-ai-filling.json").exists());
}

#[test]
fn a_clean_place_with_submodules_is_removed() {
    let w = world();
    let f = &w.f;
    let tree = f.topic();
    f.free(KEY, turn("impl"));
    f.ok(&["copy"], copy("debug", &f.head));
    f.free(&format!("{KEY}=debug"), turn("debug"));
    w.proved(&tree);
    assert!(tree.join("pushed-head.json").exists());
    // Nothing of tree's own needs the submodule's forge.
    w.hide("core");
    let gone = f.ok(&["remove", KEY], Value::Null);
    assert_eq!(gone["salvage"], Value::Null);
    assert!(!tree.exists());
    let left = f.root.join("work/clones/demo/worktrees");
    assert!(!left.exists() || fs::read_dir(left).unwrap().next().is_none());
    w.show("core");
    f.ok(&["make"], main_tree());
    f.free("host-a=demo", build());
    f.ok(&["remove", "host-a=demo"], Value::Null);
}

#[test]
fn work_in_a_submodule_is_reported_and_stays() {
    let w = world();
    let f = &w.f;
    let tree = f.topic();
    f.free(KEY, turn("impl"));
    let core = tree.join("src").join(CORE);
    let deep = tree.join("src").join(DEEP);
    let kept = |name: &str| {
        let why = w.error(&["remove", KEY], Value::Null, "not-on-forge");
        assert!(why.contains(&format!("submodule {name}")), "{why}");
        assert!(core.join("README").is_file());
    };
    fs::write(core.join("README"), "edit").unwrap();
    kept(CORE);
    f.git.run(&core, ["checkout", "README"]).unwrap();
    fs::write(deep.join("draft"), "draft").unwrap();
    kept(CORE);
    fs::remove_file(deep.join("draft")).unwrap();

    // A stash, a branch that is not checked out, and a detached commit.
    let start = rev(f, &core, "HEAD");
    fs::write(core.join("README"), "later").unwrap();
    let mut stash = testing::IDENTITY.to_vec();
    stash.push("stash");
    f.git.run(&core, stash).unwrap();
    kept(CORE);
    f.git.run(&core, ["stash", "drop"]).unwrap();
    f.git.run(&core, ["checkout", "-b", "mine"]).unwrap();
    let mine = commit(&f.git, &core, "mine", "mine", "mine");
    f.git.run(&core, ["checkout", "--detach", &start]).unwrap();
    kept(CORE);
    f.git.run(&core, ["checkout", "--detach", "mine"]).unwrap();
    f.git.run(&core, ["branch", "-D", "mine"]).unwrap();
    kept(CORE);

    // The pin is pushed, its commit is not.
    let src = tree.join("src");
    f.git.run(&src, ["add", CORE]).unwrap();
    record(f, &src);
    push(f, &src, "topic");
    let status = ["status", "--porcelain", "--ignore-submodules=none"];
    assert_eq!(f.git.run(&src, status).unwrap(), "");
    kept(CORE);
    // Its directory is gone, its repository not.
    fs::rename(&core, f.root.join("aside")).unwrap();
    let why = w.error(&["remove", KEY], Value::Null, "not-on-forge");
    assert!(why.contains("commit in submodule spec/core"), "{why}");
    fs::rename(f.root.join("aside"), &core).unwrap();

    // A failed lookup is no answer. After the push the place goes.
    w.hide("core");
    w.error(&["remove", KEY], Value::Null, "not-clean");
    w.show("core");
    f.git
        .run(
            &core,
            ["push", "origin", &format!("{mine}:refs/heads/mine")],
        )
        .unwrap();
    f.ok(&["remove", KEY], Value::Null);
    assert!(!tree.exists());
}

/// Git runs in no repository that a user put where a submodule belongs.
#[test]
fn a_foreign_repository_in_a_submodule_s_place_is_left_and_reported() {
    let w = world();
    let f = &w.f;
    let tree = f.topic();
    let core = tree.join("src").join(CORE);
    fs::remove_dir_all(&core).unwrap();
    let from = f.root.join("core.git");
    let clone = ["clone", "--quiet", from.to_str().unwrap()];
    f.git
        .run(&f.root, clone.into_iter().chain([core.to_str().unwrap()]))
        .unwrap();
    let mut again = make();
    again["create"]["branch"] = "topic".into();
    f.ok(&["make"], again);
    assert!(core.join(".git").is_dir());
    f.free(KEY, turn("impl"));
    let why = w.error(&["remove", KEY], Value::Null, "not-on-forge");
    assert!(
        why.contains("files in the place of submodule spec/core"),
        "{why}"
    );
    fs::remove_dir_all(&core).unwrap();
    f.ok(&["remove", KEY], Value::Null);
}

/// Pin `commit` of `core` in the worker's tree and push that alone.
fn pin_alone(w: &World, src: &Path, commit: &str) {
    let entry = format!("160000,{commit},{CORE}");
    w.f.git
        .run(src, ["update-index", "--cacheinfo", &entry])
        .unwrap();
    record(&w.f, src);
    push(&w.f, src, "topic");
}
fn again() -> Value {
    let mut again = make();
    again["create"]["branch"] = "topic".into();
    again
}

/// Review of #4685, P1: what is only in the tree is no proof that the forge has it.
#[test]
fn a_pinned_commit_that_only_the_tree_has_is_not_lost() {
    for refill in [false, true] {
        let w = world();
        let f = &w.f;
        let tree = f.topic();
        let core = tree.join("src").join(CORE);
        let start = rev(f, &core, "HEAD");
        f.git.run(&core, ["checkout", "-b", "mine"]).unwrap();
        let mine = commit(&f.git, &core, "mine", "mine", "mine");
        f.git.run(&core, ["checkout", "--detach", &start]).unwrap();
        pin_alone(&w, &tree.join("src"), &mine);
        if refill {
            fs::remove_dir_all(&core).unwrap();
        }
        f.ok(&["make"], again());
        assert_eq!(w.at(&tree, CORE), mine);
        f.free(KEY, turn("impl"));
        let why = w.error(&["remove", KEY], Value::Null, "not-on-forge");
        assert!(why.contains("commit in submodule spec/core"), "{why}");
        f.git.run(&core, ["push", "origin", "mine"]).unwrap();
        f.ok(&["remove", KEY], Value::Null);
    }
}

/// Review of #4685, P1: the index of a submodule outlives its directory.
#[test]
fn staged_work_without_a_directory_is_kept() {
    let w = world();
    let f = &w.f;
    let tree = f.topic();
    let core = tree.join("src").join(CORE);
    fs::write(core.join("README"), "unique").unwrap();
    f.git.run(&core, ["add", "README"]).unwrap();
    f.git
        .run(&core, ["restore", "--source=HEAD", "--worktree", "README"])
        .unwrap();
    let index = f.git.run(&core, ["rev-parse", "--absolute-git-dir"]);
    let module = PathBuf::from(index.unwrap().trim());
    let staged = || {
        let mut plain = f.git.clone();
        plain
            .env
            .push(("GIT_WORK_TREE".into(), module.as_os_str().into()));
        plain.run(&module, ["show", ":README"]).unwrap()
    };
    fs::remove_dir_all(&core).unwrap();
    f.ok(&["make"], again());
    assert_eq!(staged(), "unique");
    f.free(KEY, turn("impl"));
    let mut next = again();
    next["user"] = build();
    let why = w.error(&["make"], next, "not-clean");
    assert!(why.contains("submodule spec/core"), "{why}");
    let why = w.error(&["remove", KEY], Value::Null, "not-on-forge");
    assert!(why.contains("edit in submodule spec/core"), "{why}");
    assert_eq!(staged(), "unique");
}

/// Review of #4685, P1: a tag can be the only name of a commit.
#[test]
fn a_commit_that_only_a_tag_names_is_reported() {
    let w = world();
    let f = &w.f;
    let tree = f.topic();
    f.free(KEY, turn("impl"));
    let core = tree.join("src").join(CORE);
    let start = rev(f, &core, "HEAD");
    let mine = commit(&f.git, &core, "mine", "mine", "mine");
    let tag = |args: &[&str]| {
        let mut all = testing::IDENTITY.to_vec();
        all.extend(["-c", "advice.nestedTag=false", "tag"]);
        all.extend(args);
        f.git.run(&core, all).unwrap();
    };
    let kept = || {
        let why = w.error(&["remove", KEY], Value::Null, "not-on-forge");
        assert!(why.contains("commit in submodule spec/core"), "{why}");
    };
    tag(&["light"]);
    f.git.run(&core, ["checkout", "--detach", &start]).unwrap();
    kept();
    tag(&["-a", "-m", "one", "noted", &mine]);
    tag(&["-a", "-m", "two", "nested", "noted"]);
    tag(&["-d", "light", "noted"]);
    kept();
    f.git
        .run(&core, ["push", "origin", "refs/tags/nested"])
        .unwrap();
    f.ok(&["remove", KEY], Value::Null);
}

/// Review of #4685, P1: edits in the checkout of a submodule that the commit dropped, and
/// that the repository ignores.
#[test]
fn an_ignored_leftover_of_a_submodule_is_reported() {
    let w = world();
    let f = &w.f;
    let tree = f.topic();
    let src = tree.join("src");
    let core = src.join(CORE);
    f.git
        .run(&src, ["rm", "--quiet", "--cached", CORE])
        .unwrap();
    fs::write(src.join(".gitignore"), "/spec/\n").unwrap();
    f.git.run(&src, ["add", ".gitignore"]).unwrap();
    record(f, &src);
    push(f, &src, "topic");
    fs::write(core.join("README"), "edit").unwrap();
    f.free(KEY, turn("impl"));
    let why = w.error(&["remove", KEY], Value::Null, "not-on-forge");
    assert!(why.contains("(edit)"), "{why}");
    assert_eq!(fs::read_to_string(core.join("README")).unwrap(), "edit");
}

/// Ruling on #4685: the parent's status judges a path, whatever the submodule was called.
#[test]
fn a_leftover_of_another_name_than_its_path_is_reported() {
    let w = world();
    let f = &w.f;
    f.git.run(&f.seed, ["checkout", "topic"]).unwrap();
    let url = f.root.join("deep.git");
    let args = ["submodule", "add", "--quiet", "--name", "lib"];
    f.git
        .run(
            &f.seed,
            args.into_iter().chain([url.to_str().unwrap(), "sub"]),
        )
        .unwrap();
    record(f, &f.seed);
    push(f, &f.seed, "topic");
    let tree = f.topic();
    let src = tree.join("src");
    let sub = src.join("sub");
    let module = f.git.run(&sub, ["rev-parse", "--absolute-git-dir"]);
    let module = PathBuf::from(module.unwrap().trim());
    assert!(module.ends_with("modules/lib"));
    f.git
        .run(&src, ["rm", "--quiet", "--cached", "sub"])
        .unwrap();
    fs::write(src.join(".gitignore"), "/sub/\n").unwrap();
    f.git.run(&src, ["add", ".gitignore"]).unwrap();
    record(f, &src);
    push(f, &src, "topic");
    fs::write(sub.join("README"), "edit").unwrap();
    // As `git submodule deinit` leaves the repository.
    let unset = ["config", "--file", "config", "--unset", "core.worktree"];
    f.git.run(&module, unset).unwrap();
    fs::remove_file(sub.join(".git")).unwrap();
    f.free(KEY, turn("impl"));
    let why = w.error(&["remove", KEY], Value::Null, "not-on-forge");
    assert!(why.contains("(edit)"), "{why}");
    assert_eq!(fs::read_to_string(sub.join("README")).unwrap(), "edit");
}

/// Ruling on #4685: a repository that lost its `HEAD` is not passed over.
#[test]
fn a_broken_repository_keeps_the_tree() {
    let w = world();
    let f = &w.f;
    let tree = f.topic();
    f.free(KEY, turn("impl"));
    let core = tree.join("src").join(CORE);
    let head = f.git.run(&core, ["rev-parse", "--absolute-git-dir"]);
    let head = PathBuf::from(head.unwrap().trim()).join("HEAD");
    fs::remove_dir_all(&core).unwrap();
    let text = fs::read_to_string(&head).unwrap();
    fs::remove_file(&head).unwrap();
    // A further `HEAD` in it would look like a repository.
    for inner in ["logs", "refs/remotes"] {
        fs::remove_dir_all(head.with_file_name(inner)).unwrap();
    }
    let why = w.error(&["remove", KEY], Value::Null, "tree");
    assert!(why.contains("submodule spec/core/"), "{why}");
    assert!(head.with_file_name("config").is_file());
    fs::write(&head, text).unwrap();
    f.ok(&["remove", KEY], Value::Null);
}

/// Ruling on #4685: a copy without its record is made anew only if its submodules hold no
/// work.
#[test]
fn a_partial_copy_keeps_work_in_a_submodule() {
    let w = world();
    let f = &w.f;
    let tree = dir(&f.ok(&["copy"], copy("debug", &f.head)));
    let core = tree.join("src").join(CORE);
    let start = rev(f, &core, "HEAD");
    f.git.run(&core, ["checkout", "-b", "mine"]).unwrap();
    let mine = commit(&f.git, &core, "mine", "mine", "mine");
    f.git.run(&core, ["checkout", "--detach", &start]).unwrap();
    f.free(&format!("{KEY}=debug"), turn("debug"));
    fs::remove_file(tree.join("task.json")).unwrap();
    let why = w.error(&["copy"], copy("debug", &f.head), "not-clean");
    assert!(why.contains("commit in submodule spec/core"), "{why}");
    assert_eq!(rev(f, &core, "mine"), mine);
    f.git.run(&core, ["push", "origin", "mine"]).unwrap();
    w.proved(&dir(&f.ok(&["copy"], copy("debug", &f.head))));
}

/// The branch `topic` with ordinary files in the place of the submodule.
fn files_instead(w: &World) -> String {
    let (f, seed) = (&w.f, &w.f.seed);
    f.git.run(seed, ["checkout", "topic"]).unwrap();
    f.git.run(seed, ["rm", "--quiet", CORE]).unwrap();
    fs::create_dir_all(seed.join(CORE)).unwrap();
    for name in ["README", "own"] {
        fs::write(seed.join(CORE).join(name), "ordinary").unwrap();
    }
    f.git.run(seed, ["add", CORE]).unwrap();
    let head = record(f, seed);
    push(f, seed, "topic");
    head
}

/// Review of #4685, P1: the marker of a stopped fill outlives the commit it was made for.
#[test]
fn ordinary_files_can_take_the_place_of_a_submodule() {
    let clean = ["status", "--porcelain", "--ignored"];
    for stopped in [true, false] {
        let w = world();
        let f = &w.f;
        let key = format!("{KEY}=debug");
        let mut tree = f.root.join("work/.tasks/demo-12/demo-12-debug");
        if stopped {
            w.hide("core");
            w.error(&["copy"], copy("debug", &f.head), "tree");
            w.show("core");
        } else {
            tree = dir(&f.ok(&["copy"], copy("debug", &f.head)));
            f.free(&key, turn("debug"));
        }
        f.ok(&["copy"], f.gate());
        f.free(&format!("{KEY}=gate"), build());
        let head = files_instead(&w);
        let mut gate = f.gate();
        gate["merge"]["head"] = head.as_str().into();
        for made in [f.ok(&["copy"], copy("debug", &head)), f.ok(&["copy"], gate)] {
            let src = dir(&made).join("src");
            for name in ["README", "own"] {
                let text = fs::read_to_string(src.join(CORE).join(name)).unwrap();
                assert_eq!(text, "ordinary");
            }
            assert!(!src.join(CORE).join(".git").exists());
            assert_eq!(f.git.run(&src, clean).unwrap(), "");
        }
        f.free(&key, turn("debug"));
        f.ok(&["copy"], copy("debug", &f.head));
        w.proved(&tree);
    }
}

/// A marker that is already stale never takes the files of the present commit.
#[test]
fn a_stale_marker_takes_no_ordinary_file() {
    let w = world();
    let f = &w.f;
    let head = files_instead(&w);
    let tree = f.topic();
    let src = tree.join("src");
    let home = f.git.run(&src, ["rev-parse", "--absolute-git-dir"]);
    let home = PathBuf::from(home.unwrap().trim());
    let marker = home.join("hgl-ai-filling.json");
    fs::write(&marker, json!({"path":CORE,"name":CORE}).to_string()).unwrap();
    f.ok(&["make"], again());
    assert!(!marker.exists());
    assert_eq!(f.head(&tree), head);
    assert_eq!(
        fs::read_to_string(src.join(CORE).join("own")).unwrap(),
        "ordinary"
    );
}

#[test]
fn a_changed_address_alone_is_followed() {
    let w = world();
    let f = &w.f;
    let tree = f.topic();
    let core = f.root.join("core.git");
    let moved = f.root.join("moved.git");
    f.git
        .run(
            &f.root,
            [
                "clone",
                "--quiet",
                "--bare",
                core.to_str().unwrap(),
                moved.to_str().unwrap(),
            ],
        )
        .unwrap();
    f.git.run(&f.seed, ["checkout", "topic"]).unwrap();
    f.git
        .run(
            &f.seed,
            ["submodule", "set-url", CORE, moved.to_str().unwrap()],
        )
        .unwrap();
    f.git.run(&f.seed, ["add", ".gitmodules"]).unwrap();
    record(f, &f.seed);
    push(f, &f.seed, "topic");
    f.ok(&["make"], again());
    let at = tree.join("src").join(CORE);
    let url = f.git.run(&at, ["config", "remote.origin.url"]).unwrap();
    assert_eq!(url.trim(), moved.to_str().unwrap());
}

/// A pin of a rebased branch: the forge gave it once, and no branch has it now.
#[test]
fn a_pin_that_left_its_branch_is_no_work_of_a_user() {
    let w = world();
    let f = &w.f;
    let key = format!("{KEY}=debug");
    let mut heads = Vec::new();
    for text in ["one", "two"] {
        f.git
            .run(&w.core, ["checkout", "--detach", "origin/main"])
            .unwrap();
        let pin = commit(&f.git, &w.core, "side", text, text);
        push(f, &w.core, "side");
        let head = w.pin("topic", &pin);
        f.ok(&["copy"], copy("debug", &head));
        f.free(&key, turn("debug"));
        heads.push(head);
    }
    f.git
        .run(&w.core, ["push", "origin", "--delete", "side"])
        .unwrap();
    for head in heads.iter().chain(&heads) {
        w.proved(&dir(&f.ok(&["copy"], copy("debug", head))));
        f.free(&key, turn("debug"));
    }
    f.ok(&["remove", KEY], Value::Null);
}

/// r31 on #4685, P1: whatever a ref is called, only the forge proves its commit.
#[test]
fn a_ref_of_any_name_is_no_proof() {
    let w = world();
    let f = &w.f;
    let tree = f.topic();
    f.free(KEY, turn("impl"));
    let core = tree.join("src").join(CORE);
    // No `HEAD` stands on it, whose reflog would name it too.
    let mut args = testing::IDENTITY.to_vec();
    args.extend(["commit-tree", "-p", "HEAD", "-m", "mine", "HEAD^{tree}"]);
    let mine = f.git.run(&core, args).unwrap().trim().to_owned();
    // As the farm's forge does. A fetch in the submodule itself would find the commit.
    let forge = f.root.join("core.git");
    f.git
        .run(&forge, ["config", "uploadpack.allowAnySHA1InWant", "true"])
        .unwrap();
    f.git
        .run(&core, ["config", "core.logAllRefUpdates", "false"])
        .unwrap();
    let kept = |name: &str| {
        let why = w.error(&["remove", KEY], Value::Null, "not-on-forge");
        assert!(
            why.contains("commit in submodule spec/core"),
            "{name}: {why}"
        );
    };
    let names = [
        "refs/heads/mine",
        "refs/hgl-ai/owed/mine",
        "refs/hgl-ai/forge/mine",
        "refs/hgl-ai/placed",
        "refs/remotes/origin/keep",
        "refs/remotes/backup/mine",
        "refs/original/mine",
        "refs/worktree/mine",
    ];
    for name in names {
        // Alone, and beside the branch.
        let before = f.git.run(&core, ["rev-parse", "--verify", "-q", name]);
        f.git.run(&core, ["update-ref", name, &mine]).unwrap();
        kept(name);
        f.git
            .run(&core, ["update-ref", "refs/heads/mine", &mine])
            .unwrap();
        kept(name);
        f.git
            .run(&core, ["update-ref", "-d", "refs/heads/mine"])
            .unwrap();
        match before {
            Ok(old) => f.git.run(&core, ["update-ref", name, old.trim()]),
            Err(_) => f.git.run(&core, ["update-ref", "-d", name]),
        }
        .unwrap();
    }
    // Another's branch that the user fetched, and that is gone since, is no work while the
    // forge still has its commit.
    commit(&f.git, &w.core, "side", "side", "side");
    push(f, &w.core, "side");
    f.git.run(&core, ["fetch", "--quiet"]).unwrap();
    f.git
        .run(&w.core, ["push", "origin", "--delete", "side"])
        .unwrap();
    rev(f, &core, "refs/remotes/origin/side");
    let copied = f.root.join("aside.git");
    let mirror = ["clone", "--quiet", "--mirror", "--no-local"];
    f.git
        .run(
            &f.root,
            mirror
                .into_iter()
                .chain([forge.to_str().unwrap(), copied.to_str().unwrap()]),
        )
        .unwrap();
    // The mirror has only what a branch has.
    let whole = f.root.join("whole.git");
    fs::rename(&forge, &whole).unwrap();
    fs::rename(&copied, &forge).unwrap();
    kept("refs/remotes/origin/side");
    fs::remove_dir_all(&forge).unwrap();
    fs::rename(&whole, &forge).unwrap();
    f.ok(&["remove", KEY], Value::Null);
    assert!(!tree.exists());
}

/// The architect's amendment on #4685: `refs/stash` names only the newest stash.
#[test]
fn an_older_stash_keeps_the_tree() {
    let w = world();
    let f = &w.f;
    let tree = f.topic();
    f.free(KEY, turn("impl"));
    let core = tree.join("src").join(CORE);
    for text in ["older", "newest"] {
        fs::write(core.join("README"), text).unwrap();
        let mut stash = testing::IDENTITY.to_vec();
        stash.push("stash");
        f.git.run(&core, stash).unwrap();
    }
    let push = |stash: &str, branch: &str| {
        let to = format!("{stash}:refs/heads/{branch}");
        f.git.run(&core, ["push", "origin", &to]).unwrap();
    };
    push("stash@{0}", "newest");
    let why = w.error(&["remove", KEY], Value::Null, "not-on-forge");
    assert!(why.contains("commit in submodule spec/core"), "{why}");
    assert_eq!(
        f.git.run(&core, ["show", "stash@{1}:README"]).unwrap(),
        "older"
    );
    push("stash@{1}", "older");
    f.ok(&["remove", KEY], Value::Null);
}

/// The architect's amendment on #4685: only the reflog of `HEAD` names such a commit.
#[test]
fn a_commit_that_a_detached_head_left_keeps_the_tree() {
    let w = world();
    let f = &w.f;
    let tree = f.topic();
    f.free(KEY, turn("impl"));
    let core = tree.join("src").join(CORE);
    let start = rev(f, &core, "HEAD");
    let mine = commit(&f.git, &core, "mine", "mine", "mine");
    f.git.run(&core, ["checkout", "--detach", &start]).unwrap();
    let why = w.error(&["remove", KEY], Value::Null, "not-on-forge");
    assert!(why.contains("commit in submodule spec/core"), "{why}");
    let to = format!("{mine}:refs/heads/mine");
    f.git.run(&core, ["push", "origin", &to]).unwrap();
    f.ok(&["remove", KEY], Value::Null);
}

/// r31 on #4685, P1: Git quotes such a path where it is not read with `-z`. The case for
/// v2's trees is in `src/tests/submodules.rs`.
#[test]
fn no_removal_loses_an_edit_below_a_path_that_git_quotes() {
    let w = world();
    let f = &w.f;
    let path = "sub\"one\n\ttwo é";
    let url = f.root.join("deep.git");
    for branch in ["main", "topic"] {
        f.git.run(&f.seed, ["checkout", branch]).unwrap();
        let args = ["submodule", "add", "--quiet", "--force", "--name", "lib"];
        f.git
            .run(
                &f.seed,
                args.into_iter().chain([url.to_str().unwrap(), path]),
            )
            .unwrap();
        record(f, &f.seed);
        push(f, &f.seed, branch);
        f.git
            .run(&f.seed, ["submodule", "deinit", "--force", "--all"])
            .unwrap();
        fs::remove_dir_all(f.seed.join(path)).unwrap();
    }
    let edit = |tree: &Path| {
        let file = tree.join("src").join(path).join("README");
        assert!(file.is_file());
        fs::write(&file, "edit").unwrap();
        file
    };
    let held = |file: &Path| assert_eq!(fs::read_to_string(file).unwrap(), "edit");

    // The main tree, and a copy without its record.
    let main = edit(&dir(&f.ok(&["make"], main_tree())));
    f.free("host-a=demo", build());
    let why = w.error(&["remove", "host-a=demo"], Value::Null, "not-clean");
    assert!(why.contains("uncommitted changes"), "{why}");
    held(&main);
    let head = rev(f, &f.seed, "topic");
    let debug = dir(&f.ok(&["copy"], copy("debug", &head)));
    let file = edit(&debug);
    f.free(&format!("{KEY}=debug"), turn("debug"));
    fs::remove_file(debug.join("task.json")).unwrap();
    w.error(&["copy"], copy("debug", &head), "not-clean");
    held(&file);
    fs::write(&file, "deep").unwrap();
    f.git
        .run(file.parent().unwrap(), ["checkout", "README"])
        .unwrap();

    // The whole place, where the worker's commit dropped the submodule.
    let tree = f.topic();
    let src = tree.join("src");
    f.git
        .run(&src, ["rm", "--quiet", "--cached", path])
        .unwrap();
    record(f, &src);
    push(f, &src, "topic");
    let file = edit(&tree);
    fs::write(src.join("README"), "ours").unwrap();
    f.free(KEY, turn("impl"));
    w.error(&["remove", KEY], Value::Null, "not-on-forge");
    held(&file);
    // Without the edit nobody works there, and the parent's own edit is saved.
    f.git
        .run(file.parent().unwrap(), ["checkout", "README"])
        .unwrap();
    let gone = f.ok(&["remove", KEY, "--salvage"], Value::Null);
    let patch = fs::read_to_string(gone["salvage"].as_str().unwrap()).unwrap();
    assert!(patch.contains("+ours"), "{patch}");
    assert!(!tree.exists());
}

/// hgl-ai#4780: a patch holds nothing of a submodule. For the operator the place goes to
/// salvage whole, where Git still reads the submodule, and the task goes on.
#[test]
fn the_operator_gets_past_work_in_a_submodule() {
    let w = world();
    let f = &w.f;
    let tree = f.topic();
    let core = tree.join("src").join(CORE);
    let deep = tree.join("src").join(DEEP);
    let mine = commit(&f.git, &core, "mine", "mine", "mine");
    fs::write(core.join("README"), "staged").unwrap();
    f.git.run(&core, ["add", "README"]).unwrap();
    fs::write(deep.join("draft"), "draft").unwrap();
    f.free(KEY, turn("impl"));
    let why = w.error(&["remove", KEY], Value::Null, "not-on-forge");
    assert!(why.contains("hgl-ai bridge override tree remove"), "{why}");
    // A Git that was killed left it. No checkout may lead back to the place for that.
    let module = f.git.run(&core, ["rev-parse", "--absolute-git-dir"]);
    let module = PathBuf::from(module.unwrap().trim());
    // Another file may name the checkout as well.
    let names = format!("[core]\n\tworktree = \"{}\"\n", core.display());
    fs::write(module.join("extra"), names).unwrap();
    f.git
        .run(&core, ["config", "include.path", "extra"])
        .unwrap();
    let named = ["config", "--includes", "--get", "core.worktree"];
    let set = f.git.run(&core, named).unwrap();
    assert_eq!(Path::new(set.trim()), core);
    drop(old_lock(&module.join("config.lock")));
    let why = w.error(&["remove", KEY], Value::Null, "tree");
    assert!(why.contains("hgl-ai bridge override tree remove"), "{why}");

    let gone = f.ok(&["remove", KEY, "--salvage"], Value::Null);
    assert!(!tree.parent().unwrap().exists());
    let kept = PathBuf::from(gone["salvage"].as_str().unwrap()).join("demo-12/src");
    let status = |path: &str| {
        let at = kept.join(path);
        let top = f.git.run(&at, ["rev-parse", "--show-toplevel"]).unwrap();
        assert_eq!(Path::new(top.trim()), at);
        f.git.run(&at, ["status", "--porcelain"]).unwrap()
    };
    assert_eq!(rev(f, &kept.join(CORE), "HEAD"), mine);
    assert!(status(CORE).contains("M  README"));
    let named = f.git.output(&kept.join(CORE), named).unwrap();
    assert_eq!(named.code, Some(1), "{}", named.stdout);
    assert!(status(DEEP).contains("?? draft"));

    let mut next = again();
    next["life"] = 70.into();
    w.proved(&dir(&f.ok(&["make"], next)));
    // Another command prunes what no checkout uses. The kept one is in use.
    assert_eq!(rev(f, &kept.join(CORE), "HEAD"), mine);
}

/// Only the forge of the task's repository says that nothing is known yet. A submodule's can
/// be gone for good, and the whole place holds its work as well.
#[test]
fn a_submodule_whose_forge_does_not_answer_is_kept_whole() {
    let w = world();
    let f = &w.f;
    let tree = f.topic();
    let core = tree.join("src").join(CORE);
    let mine = commit(&f.git, &core, "mine", "mine", "mine");
    f.free(KEY, turn("impl"));
    w.hide("core");
    f.disconnect();
    w.error(&["remove", KEY, "--salvage"], Value::Null, "not-clean");
    assert_eq!(rev(f, &core, "HEAD"), mine);
    fs::rename(f.root.join("offline"), f.root.join("demo.git")).unwrap();
    let gone = f.ok(&["remove", KEY, "--salvage"], Value::Null);
    let kept = PathBuf::from(gone["salvage"].as_str().unwrap()).join("demo-12/src");
    assert_eq!(rev(f, &kept.join(CORE), "HEAD"), mine);
    w.show("core");
    let mut next = again();
    next["life"] = 70.into();
    w.proved(&dir(&f.ok(&["make"], next)));
}

/// A second forge of `core`, with what the first one has now.
fn mirror(w: &World) -> PathBuf {
    let from = w.f.root.join("core.git");
    let to = w.f.root.join("moved.git");
    let clone = ["clone", "--quiet", "--bare"];
    let paths = [from.to_str().unwrap(), to.to_str().unwrap()];
    w.f.git
        .run(&w.f.root, clone.into_iter().chain(paths))
        .unwrap();
    to
}
/// Name `url` for `core` in the `.gitmodules` of `repo`, and nothing else.
fn readdress(w: &World, repo: &Path, url: &Path) {
    let key = format!("submodule.{CORE}.url");
    let args = ["config", "--file", ".gitmodules", &key];
    w.f.git
        .run(repo, args.into_iter().chain([url.to_str().unwrap()]))
        .unwrap();
    w.f.git.run(repo, ["add", ".gitmodules"]).unwrap();
}
fn origin(w: &World, tree: &Path) -> String {
    let at = tree.join("src").join(CORE);
    let url = w.f.git.run(&at, ["config", "remote.origin.url"]).unwrap();
    url.trim().to_owned()
}
/// Only the ordinary files of [`files_instead`] stand in the place of the submodule.
fn only_ordinary(w: &World, tree: &Path) {
    let src = tree.join("src");
    let mut names: Vec<_> = fs::read_dir(src.join(CORE))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["README", "own"]);
    for name in names {
        let text = fs::read_to_string(src.join(CORE).join(name)).unwrap();
        assert_eq!(text, "ordinary");
    }
    let status = ["status", "--porcelain", "--ignored"];
    assert_eq!(w.f.git.run(&src, status).unwrap(), "");
}

/// #4717: Git's own `sync` passes over the repository of a submodule without a directory.
#[test]
fn a_submodule_that_comes_back_follows_its_changed_address() {
    for new_pin in [true, false] {
        let w = world();
        let f = &w.f;
        let key = format!("{KEY}=debug");
        let tree = dir(&f.ok(&["copy"], copy("debug", &f.head)));
        let mut pin = w.at(&tree, CORE);
        f.free(&key, turn("debug"));
        f.git.run(&f.seed, ["checkout", "topic"]).unwrap();
        f.git.run(&f.seed, ["rm", "--quiet", CORE]).unwrap();
        let bare = record(f, &f.seed);
        push(f, &f.seed, "topic");
        f.ok(&["copy"], copy("debug", &bare));
        assert!(!tree.join("src").join(CORE).exists());
        f.free(&key, turn("debug"));

        let moved = mirror(&w);
        if new_pin {
            let to = ["remote", "set-url", "origin", moved.to_str().unwrap()];
            f.git.run(&w.core, to).unwrap();
            pin = w.next_core_again();
        }
        f.git
            .run(&f.seed, ["checkout", &f.head, "--", ".gitmodules"])
            .unwrap();
        readdress(&w, &f.seed, &moved);
        let entry = format!("160000,{pin},{CORE}");
        f.git
            .run(&f.seed, ["update-index", "--add", "--cacheinfo", &entry])
            .unwrap();
        let head = record(f, &f.seed);
        push(f, &f.seed, "topic");
        // The first forge is gone: nothing may ask it.
        w.hide("core");
        f.ok(&["copy"], copy("debug", &head));
        assert_eq!(w.at(&tree, CORE), pin);
        assert_eq!(origin(&w, &tree), moved.to_str().unwrap());
        w.proved(&tree);
    }
}

/// Ruling on #4685: the forge that `.gitmodules` names now decides at a removal.
#[test]
fn a_removal_asks_the_new_forge_of_a_submodule_without_a_directory() {
    for deinit in [false, true] {
        let w = world();
        let f = &w.f;
        let tree = f.topic();
        let src = tree.join("src");
        let core = src.join(CORE);
        let moved = mirror(&w);
        let start = rev(f, &core, "HEAD");
        f.git.run(&core, ["checkout", "-b", "mine"]).unwrap();
        commit(&f.git, &core, "mine", "mine", "mine");
        f.git.run(&core, ["push", "origin", "mine"]).unwrap();
        f.git.run(&core, ["checkout", "--detach", &start]).unwrap();
        readdress(&w, &src, &moved);
        record(f, &src);
        push(f, &src, "topic");
        if deinit {
            f.git
                .run(&src, ["submodule", "deinit", "--force", CORE])
                .unwrap();
        } else {
            fs::remove_dir_all(&core).unwrap();
        }
        f.free(KEY, turn("impl"));
        // Git cannot take the new address: the old forge is no answer.
        let lock = f.root.join("work/clones/demo/config.lock");
        fs::write(&lock, "held").unwrap();
        let why = w.error(&["remove", KEY], Value::Null, "tree");
        assert!(why.contains("submodule spec/core"), "{why}");
        fs::remove_file(lock).unwrap();
        let why = w.error(&["remove", KEY], Value::Null, "not-on-forge");
        assert!(why.contains("commit in submodule spec/core"), "{why}");
        let first = f.root.join("core.git");
        f.git
            .run(&first, ["push", moved.to_str().unwrap(), "mine"])
            .unwrap();
        f.ok(&["remove", KEY], Value::Null);
        assert!(!tree.exists());
    }
}

/// Review of #4821: the address of a nested submodule is relative to its parent's.
#[test]
fn a_removal_resolves_a_nested_address_against_the_new_forge() {
    let w = world();
    let f = &w.f;
    let args = ["config", "--file", ".gitmodules"];
    let relative = ["submodule.spec/deep.url", "../deep.git"];
    f.git
        .run(&w.core, args.into_iter().chain(relative))
        .unwrap();
    f.git.run(&w.core, ["add", ".gitmodules"]).unwrap();
    let pin = record(f, &w.core);
    push(f, &w.core, "main");
    w.pin("topic", &pin);
    let tree = f.topic();
    let src = tree.join("src");
    let deep = src.join(DEEP);
    let other = f.root.join("other");
    for repo in ["core.git", "deep.git"] {
        let paths = [f.root.join(repo), other.join(repo)];
        let clone = ["clone", "--quiet", "--bare"].into_iter();
        f.git
            .run(
                &f.root,
                clone.chain(paths.iter().map(|p| p.to_str().unwrap())),
            )
            .unwrap();
    }
    let start = rev(f, &deep, "HEAD");
    f.git.run(&deep, ["checkout", "-b", "mine"]).unwrap();
    commit(&f.git, &deep, "mine", "mine", "mine");
    f.git.run(&deep, ["push", "origin", "mine"]).unwrap();
    f.git.run(&deep, ["checkout", "--detach", &start]).unwrap();
    readdress(&w, &src, &other.join("core.git"));
    record(f, &src);
    push(f, &src, "topic");
    fs::remove_dir_all(src.join(CORE)).unwrap();
    f.free(KEY, turn("impl"));
    let why = w.error(&["remove", KEY], Value::Null, "not-on-forge");
    assert!(
        why.contains(&format!("commit in submodule {DEEP}")),
        "{why}"
    );
    let to = other.join("deep.git");
    f.git
        .run(
            &f.root.join("deep.git"),
            ["push", to.to_str().unwrap(), "mine"],
        )
        .unwrap();
    f.ok(&["remove", KEY], Value::Null);
    assert!(!tree.exists());
}

/// #4717: a review tree becomes the worker's at a branch with files in the submodule's place.
#[test]
fn a_conversion_leaves_nothing_of_a_replaced_submodule() {
    let w = world();
    let f = &w.f;
    f.git.run(&f.seed, ["checkout", "topic"]).unwrap();
    fs::write(f.seed.join(".gitignore"), "/build/\n").unwrap();
    fs::write(f.seed.join("CMakeLists.txt"), "").unwrap();
    f.git
        .run(&f.seed, ["add", ".gitignore", "CMakeLists.txt"])
        .unwrap();
    let head = record(f, &f.seed);
    push(f, &f.seed, "topic");
    let tree = dir(&f.ok(&["make"], review(&head)));
    f.free(KEY, turn("review"));
    let pin = w.at(&tree, CORE);
    files_instead(&w);
    fs::create_dir_all(f.seed.join("build")).unwrap();
    fs::write(f.seed.join("build/out"), "tracked").unwrap();
    f.git.run(&f.seed, ["add", "--force", "build/out"]).unwrap();
    let next = record(f, &f.seed);
    push(f, &f.seed, "topic");

    // Git overwrites no ignored file. The refused move leaves the tree as it was.
    let own = tree.join("src/build/out");
    fs::create_dir_all(own.parent().unwrap()).unwrap();
    fs::write(&own, "mine").unwrap();
    let before = f.head(&tree);
    w.error(&["make"], again(), "tree");
    assert_eq!(fs::read_to_string(&own).unwrap(), "mine");
    assert_eq!(f.head(&tree), before);
    assert_eq!(w.at(&tree, CORE), pin);
    w.proved(&tree);

    fs::remove_dir_all(own.parent().unwrap()).unwrap();
    let made = f.ok(&["make"], again());
    assert_eq!(made["file"]["review"], false);
    assert_eq!(dir(&made), tree);
    assert_eq!(f.head(&tree), next);
    only_ordinary(&w, &tree);
}

/// #4717: so does the restore of a worker's detached checkout, also from a commit that
/// has no such submodule while its directory still stands there.
#[test]
fn a_restore_leaves_nothing_of_a_replaced_submodule() {
    for leftover in [false, true] {
        let w = world();
        let f = &w.f;
        let tree = f.topic();
        let src = tree.join("src");
        let head = files_instead(&w);
        let mut at = f.head.clone();
        if leftover {
            f.git
                .run(&f.seed, ["checkout", "-B", "bare", &f.head])
                .unwrap();
            f.git
                .run(&f.seed, ["rm", "--quiet", "--cached", CORE])
                .unwrap();
            at = record(f, &f.seed);
            push(f, &f.seed, "bare");
            f.git.run(&src, ["fetch", "origin", "bare"]).unwrap();
        }
        f.git.run(&src, ["checkout", "--detach", &at]).unwrap();
        assert!(src.join(CORE).join(".git").is_file());
        // The branch cannot move: the checkout goes back, and the directory as it was.
        let pin = w.at(&tree, CORE);
        let lock = f.root.join("work/clones/demo/refs/heads/topic.lock");
        fs::write(&lock, "held").unwrap();
        w.error(&["make"], again(), "not-clean");
        assert_eq!(f.head(&tree), at);
        assert!(src.join(CORE).join(".git").is_file());
        assert_eq!(w.at(&tree, CORE), pin);
        assert!(src.join(DEEP).join("README").is_file());
        if !leftover {
            w.proved(&tree);
        }
        fs::remove_file(lock).unwrap();
        f.ok(&["make"], again());
        assert_eq!(f.head(&tree), head);
        let on = f.git.run(&src, ["symbolic-ref", "--short", "HEAD"]);
        assert_eq!(on.unwrap().trim(), "topic");
        only_ordinary(&w, &tree);
    }
}

/// Review of #4821: without an entry in `.gitmodules` nothing names the forge to ask.
#[test]
fn a_removal_is_refused_where_no_entry_names_the_forge() {
    for gone in [false, true] {
        let w = world();
        let f = &w.f;
        let tree = f.topic();
        let src = tree.join("src");
        let section = format!("submodule.{CORE}");
        let args = ["config", "--file", ".gitmodules", "--remove-section"];
        f.git
            .run(&src, args.into_iter().chain([section.as_str()]))
            .unwrap();
        f.git.run(&src, ["add", ".gitmodules"]).unwrap();
        record(f, &src);
        push(f, &src, "topic");
        if gone {
            fs::remove_dir_all(src.join(CORE)).unwrap();
        }
        f.free(KEY, turn("impl"));
        let why = w.error(&["remove", KEY], Value::Null, "tree");
        assert!(why.contains("submodule spec/core: no entry"), "{why}");
        assert!(tree.exists());
        readdress(&w, &src, &f.root.join("core.git"));
        let path = [format!("{section}.path"), CORE.to_owned()];
        let args = ["config", "--file", ".gitmodules"].into_iter();
        f.git
            .run(&src, args.chain(path.iter().map(String::as_str)))
            .unwrap();
        f.git.run(&src, ["add", ".gitmodules"]).unwrap();
        record(f, &src);
        push(f, &src, "topic");
        f.ok(&["remove", KEY], Value::Null);
    }
}

/// Review of #4821: a new pin is not fetched from the address that was set before.
#[test]
fn a_pin_without_an_address_is_not_fetched() {
    let w = world();
    let f = &w.f;
    let tree = f.topic();
    let before = w.at(&tree, CORE);
    let next = w.next_core_again();
    w.pin("topic", &next);
    let key = format!("submodule.{CORE}.url");
    f.git
        .run(
            &f.seed,
            ["config", "--file", ".gitmodules", "--unset", &key],
        )
        .unwrap();
    f.git.run(&f.seed, ["add", ".gitmodules"]).unwrap();
    record(f, &f.seed);
    push(f, &f.seed, "topic");
    let why = w.error(&["make"], again(), "tree");
    assert!(why.contains("submodule spec/core: no address"), "{why}");
    assert_eq!(w.at(&tree, CORE), before);
    readdress(&w, &f.seed, &f.root.join("core.git"));
    record(f, &f.seed);
    push(f, &f.seed, "topic");
    f.ok(&["make"], again());
    assert_eq!(w.at(&tree, CORE), next);
    w.proved(&tree);
}

/// Review of #4821: only a turn gets a tree whose `.gitmodules` needs a repair, and nothing
/// is filled below the submodule that has no address.
#[test]
fn only_a_turn_gets_a_tree_with_a_submodule_without_an_address() {
    let w = world();
    let f = &w.f;
    let tree = f.topic();
    let src = tree.join("src");
    let pin = w.at(&tree, CORE);
    let key = format!("submodule.{CORE}.url");
    f.git
        .run(&src, ["config", "--file", ".gitmodules", "--unset", &key])
        .unwrap();
    f.git.run(&src, ["add", ".gitmodules"]).unwrap();
    record(f, &src);
    push(f, &src, "topic");
    fs::remove_dir_all(src.join(DEEP)).unwrap();
    f.ok(&["make"], again());
    assert_eq!(w.at(&tree, CORE), pin);
    assert!(!src.join(DEEP).join("README").exists());
    f.free(KEY, turn("impl"));
    let mut next = again();
    next["user"] = build();
    let why = w.error(&["make"], next.clone(), "tree");
    assert!(why.contains("submodule spec/core: no address"), "{why}");
    readdress(&w, &src, &f.root.join("core.git"));
    record(f, &src);
    push(f, &src, "topic");
    f.ok(&["make"], next);
    w.proved(&tree);
}

/// Review of #4821: a turn gets no tree either if Git fails to take the new address.
#[test]
fn a_failure_to_take_an_address_is_no_repair() {
    let w = world();
    let f = &w.f;
    let tree = f.topic();
    let src = tree.join("src");
    let moved = mirror(&w);
    let module = f
        .git
        .run(&src.join(CORE), ["rev-parse", "--absolute-git-dir"])
        .unwrap();
    readdress(&w, &src, &moved);
    record(f, &src);
    push(f, &src, "topic");
    let lock = PathBuf::from(module.trim()).join("config.lock");
    fs::write(&lock, "held").unwrap();
    let why = w.error(&["make"], again(), "tree");
    assert!(why.contains("submodule spec/core"), "{why}");
    fs::remove_file(lock).unwrap();
    f.ok(&["make"], again());
    assert_eq!(origin(&w, &tree), moved.to_str().unwrap());
}

/// hgl-ai#3088: the staged pin is all that is in the way. The submodule is as tree left it.
#[test]
fn a_recovery_names_a_submodule_whose_pin_is_staged() {
    let w = world();
    let f = &w.f;
    let src = f.topic().join("src");
    f.git.run(&src, ["checkout", "--detach"]).unwrap();
    let pin = rev(f, &w.core, "HEAD~1");
    let entry = format!("160000,{pin},{CORE}");
    f.git
        .run(&src, ["update-index", "--cacheinfo", &entry])
        .unwrap();
    let mut ask = again();
    ask["recover"] = json!({"turn":ask["user"]["turn"]});
    ask["user"]["turn"] = "20261219T114500Z-impl".into();
    let made = f.ok(&["make"], ask);
    assert_eq!(made["refresh"]["files"], json!([CORE]));
    let staged = f.git.run(&src, ["rev-parse", &format!(":{CORE}")]);
    assert_eq!(staged.unwrap().trim(), pin);
}

/// The same on the tree's own branch, where a push moves the pin to a third commit.
#[test]
fn a_recovery_names_a_staged_pin_that_a_push_changes() {
    let w = world();
    let f = &w.f;
    let tree = f.topic();
    let src = tree.join("src");
    let pin = rev(f, &w.core, "HEAD~1");
    w.pin("topic", &w.next_core());
    let entry = format!("160000,{pin},{CORE}");
    f.git
        .run(&src, ["update-index", "--cacheinfo", &entry])
        .unwrap();
    w.error(&["make"], again(), "not-clean");
    let mut ask = again();
    ask["recover"] = json!({"turn":ask["user"]["turn"]});
    ask["user"]["turn"] = "20261219T114500Z-impl".into();
    let made = f.ok(&["make"], ask);
    assert_eq!(made["refresh"]["files"], json!([CORE]));
    assert_eq!(f.head(&tree), f.head);
    let staged = f.git.run(&src, ["rev-parse", &format!(":{CORE}")]);
    assert_eq!(staged.unwrap().trim(), pin);
}
