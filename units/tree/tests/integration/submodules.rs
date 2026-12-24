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
        let why = w.error(&["remove", KEY, "--salvage"], Value::Null, "not-clean");
        assert!(why.contains("submodule spec/core"), "{why}");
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
    assert!(why.contains("submodule spec/core: holds files"), "{why}");
    fs::remove_dir_all(&core).unwrap();
    f.ok(&["remove", KEY], Value::Null);
}
