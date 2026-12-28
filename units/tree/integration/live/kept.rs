//! What a task has outside its commits: its stash, and files beside the checkouts.
use super::*;

/// The trees of tasks 12 and 13, in one shared clone.
fn two_tasks(f: &Fixture) -> (PathBuf, PathBuf) {
    let first = dir(&f.ok(&["make"], make())).join("src");
    (first, dir(&f.ok(&["make"], other())).join("src"))
}

fn other() -> Value {
    let mut other = make();
    other["task"]["issue"] = 13.into();
    other["user"]["seat"]["issue"] = 13.into();
    other
}

fn with_identity<'a>(args: &[&'a str]) -> Vec<&'a str> {
    [&testing::IDENTITY[..], args].concat()
}

fn stashed(f: &Fixture, src: &Path) -> String {
    f.git.run(src, ["stash", "list"]).unwrap()
}

/// The README of each entry that was set aside.
fn aside(f: &Fixture, src: &Path) -> Vec<String> {
    let refs = [
        "for-each-ref",
        "--format=%(objectname)",
        "refs/hgl-ai/stash",
    ];
    let mut found: Vec<_> = f
        .git
        .run(src, refs)
        .unwrap()
        .lines()
        .map(|oid| f.git.run(src, ["show", &format!("{oid}:README")]).unwrap())
        .collect();
    found.sort();
    found
}

fn shared(f: &Fixture) -> PathBuf {
    f.root.join("work/clones/demo")
}

fn hook(f: &Fixture) -> PathBuf {
    shared(f).join("hooks/reference-transaction")
}

/// Put `text` in the shared stash as a Git without hooks does.
fn stash_unhooked(f: &Fixture, src: &Path, text: &str) {
    fs::write(src.join("README"), text).unwrap();
    let unhooked = ["-c", "core.hooksPath=/dev/null", "stash"];
    f.git.run(src, with_identity(&unhooked)).unwrap();
}

fn assert_refused(f: &Fixture, src: &Path, args: &[&str]) {
    let refused = f.git.output(src, with_identity(args)).unwrap();
    assert!(!refused.ok, "{refused:?}");
    assert!(
        refused.stderr.contains("git stash is refused"),
        "{refused:?}"
    );
}

#[test]
fn a_stash_in_one_task_is_not_seen_in_another() {
    let f = Fixture::new();
    let (first, second) = two_tasks(&f);
    fs::write(first.join("README"), "mine\n").unwrap();
    // The last is the message of Git's own autostash.
    for args in [
        &["stash"][..],
        &["stash", "push", "-m", "keep this"],
        &["stash", "push", "-m", "autostash"],
    ] {
        assert_refused(&f, &first, args);
        assert_eq!(fs::read_to_string(first.join("README")).unwrap(), "mine\n");
        for src in [&first, &second] {
            assert_eq!(stashed(&f, src), "");
        }
    }
    assert!(!f.git.output(&second, ["stash", "pop"]).unwrap().ok);
    assert_eq!(
        fs::read_to_string(second.join("README")).unwrap(),
        "hello\n"
    );
    // Other refs move as before.
    commit(&f.git, &first, "README", "mine\n", "work");
}

/// The entry is never in the shared list, also where it cannot get a ref of its own.
#[test]
fn an_entry_that_cannot_be_set_aside_is_not_shared() {
    let f = Fixture::new();
    let (first, second) = two_tasks(&f);
    // A ref of this name leaves no room for one below it.
    f.git
        .run(&first, ["update-ref", "refs/hgl-ai/stash", "HEAD"])
        .unwrap();
    fs::write(first.join("README"), "mine\n").unwrap();
    assert_refused(&f, &first, &["stash", "push", "-m", "autostash"]);
    assert_eq!(stashed(&f, &second), "");
    assert_eq!(fs::read_to_string(first.join("README")).unwrap(), "mine\n");
}

#[test]
fn no_tree_is_given_out_while_an_entry_stays_shared() {
    let f = Fixture::new();
    let first = dir(&f.ok(&["make"], make())).join("src");
    stash_unhooked(&f, &first, "one\n");
    stash_unhooked(&f, &first, "two\n");
    f.git
        .run(&first, ["update-ref", "refs/hgl-ai/stash", "HEAD"])
        .unwrap();
    f.err(&["make"], other(), "tree");
    assert_eq!(stashed(&f, &first).lines().count(), 2);
    f.git
        .run(&first, ["update-ref", "-d", "refs/hgl-ai/stash"])
        .unwrap();
    f.ok(&["make"], other());
    assert_eq!(stashed(&f, &first), "");
    assert_eq!(aside(&f, &first), ["one\n", "two\n"]);
}

/// A tree from before the hook, whose detached checkout goes back to its branch.
#[test]
fn a_reused_detached_tree_gets_the_hook() {
    let f = Fixture::new();
    let src = f.topic().join("src");
    f.git.run(&src, ["checkout", "--detach"]).unwrap();
    stash_unhooked(&f, &src, "old\n");
    fs::remove_file(hook(&f)).unwrap();
    f.topic();
    assert_eq!(stashed(&f, &src), "");
    assert_eq!(aside(&f, &src), ["old\n"]);
    fs::write(src.join("README"), "mine\n").unwrap();
    assert_refused(&f, &src, &["stash"]);
}

#[test]
fn another_hooks_path_does_not_switch_the_hook_off() {
    let f = Fixture::new();
    let config = format!("[core]\nhooksPath = \"{}/elsewhere\"\n", f.root.display());
    fs::write(f.root.join("gitconfig"), config).unwrap();
    let first = dir(&f.ok(&["make"], make())).join("src");
    fs::write(first.join("README"), "mine\n").unwrap();
    assert_refused(&f, &first, &["stash"]);
    // As a task's own tools set it, for every tree of the clone.
    f.git
        .run(&first, ["config", "core.hooksPath", ".husky"])
        .unwrap();
    f.ok(&["make"], other());
    assert_refused(&f, &first, &["stash"]);
    // One of a single worktree goes before the clone's.
    f.git
        .run(&first, ["config", "extensions.worktreeConfig", "true"])
        .unwrap();
    f.git
        .run(&shared(&f), ["config", "--unset", "core.bare"])
        .unwrap();
    f.git
        .run(&shared(&f), ["config", "--worktree", "core.bare", "true"])
        .unwrap();
    f.git
        .run(&first, ["config", "--worktree", "core.hooksPath", ".husky"])
        .unwrap();
    f.err(&["make"], make(), "tree");
}

#[test]
fn a_configured_directory_with_a_hook_is_not_switched_off() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new();
    let first = dir(&f.ok(&["make"], make())).join("src");
    // Git reads an unquoted `#` in a configuration file as the start of a comment.
    let theirs = f.root.join("theirs#1");
    fs::create_dir(&theirs).unwrap();
    let hook = theirs.join("pre-commit");
    fs::write(&hook, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    let set = ["config", "core.hooksPath", theirs.to_str().unwrap()];
    f.git.run(&first, set).unwrap();
    let (code, refused) = f.call(&["make"], other());
    assert_eq!((code, &refused["code"]), (1, &json!("tree")));
    let why = refused["error"].as_str().unwrap();
    assert!(why.contains("has the hook pre-commit"), "{why}");
    let kept = f.git.run(&first, ["config", "core.hooksPath"]).unwrap();
    assert_eq!(Path::new(kept.trim()), theirs);
    // The same from a login's configuration, with the clone's own in place.
    f.git
        .run(&first, ["config", "--unset", "core.hooksPath"])
        .unwrap();
    let config = format!("[core]\nhooksPath = \"{}\"\n", theirs.display());
    fs::write(f.root.join("gitconfig"), config).unwrap();
    f.err(&["make"], other(), "tree");
    fs::remove_file(&hook).unwrap();
    f.ok(&["make"], other());
}

#[test]
fn a_fifo_in_place_of_the_hook_is_refused_without_a_wait() {
    let f = Fixture::new();
    fs::create_dir_all(hook(&f).parent().unwrap()).unwrap();
    let made = Command::new("mkfifo").arg(hook(&f)).status().unwrap();
    assert!(made.success());
    f.err(&["make"], make(), "tree");
    fs::remove_file(hook(&f)).unwrap();
    f.ok(&["make"], make());
    // And in place of the log, when the list is removed. A link is refused too.
    let log = shared(&f).join("logs/refs/stash");
    let src = f.root.join("work/.tasks/demo#12/demo#12/src");
    stash_unhooked(&f, &src, "one\n");
    let moved = f.root.join("log");
    fs::rename(&log, &moved).unwrap();
    let made = Command::new("mkfifo").arg(&log).status().unwrap();
    assert!(made.success());
    f.err(&["make"], make(), "tree");
    fs::remove_file(&log).unwrap();
    std::os::unix::fs::symlink(&moved, &log).unwrap();
    f.err(&["make"], make(), "tree");
    assert!(shared(&f).join("refs/stash").exists());
    fs::remove_file(&log).unwrap();
    fs::rename(&moved, &log).unwrap();
    f.ok(&["make"], make());
    assert_eq!(aside(&f, &src), ["one\n"]);
}

/// Another Git can store an entry and then the first one again: the tip is as before, and
/// only the log has the other.
#[test]
fn an_entry_that_only_the_log_has_is_kept() {
    let f = Fixture::new();
    let src = dir(&f.ok(&["make"], make())).join("src");
    let tip = || {
        let tip = f.git.run(&src, ["rev-parse", "refs/stash"]).unwrap();
        tip.trim().to_owned()
    };
    stash_unhooked(&f, &src, "one\n");
    let one = tip();
    stash_unhooked(&f, &src, "two\n");
    let again = ["-c", "core.hooksPath=/dev/null", "stash", "store", &one];
    f.git.run(&src, with_identity(&again)).unwrap();
    assert_eq!(tip(), one);
    // A task does not remove the list, whose entries can be of others.
    assert!(!f.git.output(&src, ["stash", "clear"]).unwrap().ok);
    assert_eq!(stashed(&f, &src).lines().count(), 3);
    f.ok(&["make"], other());
    assert_eq!(stashed(&f, &src), "");
    assert_eq!(aside(&f, &src), ["one\n", "two\n"]);
}

/// A relative setting names a directory in each worktree. Only the first task's has one.
#[test]
fn a_relative_hooks_directory_of_another_tree_is_not_switched_off() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new();
    let first = dir(&f.ok(&["make"], make())).join("src");
    fs::create_dir(first.join(".husky")).unwrap();
    let hook = ".husky/pre-commit";
    commit(&f.git, &first, hook, "#!/bin/sh\nexit 0\n", "hook");
    fs::set_permissions(first.join(hook), fs::Permissions::from_mode(0o755)).unwrap();
    f.git
        .run(&first, ["config", "core.hooksPath", ".husky"])
        .unwrap();
    f.err(&["make"], other(), "tree");
    let kept = f.git.run(&first, ["config", "core.hooksPath"]).unwrap();
    assert_eq!(kept.trim(), ".husky");
}

#[test]
fn a_clone_with_another_ref_storage_is_refused() {
    let f = Fixture::new();
    fs::create_dir_all(shared(&f)).unwrap();
    let init = ["init", "--quiet", "--bare", "--ref-format=reftable"];
    let made = f.git.output(&shared(&f), init).unwrap();
    if made.code == Some(129) && made.stderr.contains("unknown option") {
        eprintln!("skipped: this Git has no reftable");
        return;
    }
    assert!(made.ok, "{made:?}");
    let (code, refused) = f.call(&["make"], make());
    assert_eq!((code, &refused["code"]), (1, &json!("tree")));
    let why = refused["error"].as_str().unwrap();
    assert!(why.contains("refs as reftable"), "{why}");
}

#[test]
fn a_hook_of_someone_else_is_kept_and_reported() {
    let f = Fixture::new();
    let theirs = "#!/bin/sh\nexit 0\n";
    fs::create_dir_all(hook(&f).parent().unwrap()).unwrap();
    fs::write(hook(&f), theirs).unwrap();
    let (code, refused) = f.call(&["make"], make());
    assert_eq!((code, &refused["code"]), (1, &json!("tree")));
    let why = refused["error"].as_str().unwrap();
    assert!(why.contains("another reference-transaction hook"), "{why}");
    assert_eq!(fs::read_to_string(hook(&f)).unwrap(), theirs);
    fs::remove_file(hook(&f)).unwrap();
    f.ok(&["make"], make());
}

#[test]
fn an_autostash_that_does_not_apply_is_kept_from_other_tasks() {
    let f = Fixture::new();
    let (first, second) = two_tasks(&f);
    f.git.run(&first, ["checkout", "-b", "side"]).unwrap();
    commit(&f.git, &first, "README", "side\n", "side");
    f.git.run(&first, ["checkout", "q12-fix"]).unwrap();
    fs::write(first.join("README"), "mine\n").unwrap();
    let merged = f
        .git
        .output(&first, with_identity(&["merge", "--autostash", "side"]))
        .unwrap();
    assert!(merged.stderr.contains("git stash apply"), "{merged:?}");
    for src in [&first, &second] {
        assert_eq!(stashed(&f, src), "");
    }
    assert_eq!(aside(&f, &first), ["mine\n"]);
}

/// Entries from before the hook, or of a Git that ran without it.
#[test]
fn make_sets_the_shared_stash_aside_whole() {
    let f = Fixture::new();
    let first = dir(&f.ok(&["make"], make())).join("src");
    for text in ["one\n", "two\n"] {
        stash_unhooked(&f, &first, text);
    }
    assert_eq!(stashed(&f, &first).lines().count(), 2);
    let second = dir(&f.ok(&["make"], other())).join("src");
    for src in [&first, &second] {
        assert_eq!(stashed(&f, src), "");
    }
    assert_eq!(aside(&f, &second), ["one\n", "two\n"]);
}

#[test]
fn removal_keeps_the_files_beside_the_checkouts_of_work_that_did_not_land() {
    let f = Fixture::new();
    let worker = dir(&f.ok(&["make"], make()));
    let test = dir(&f.ok(&["copy"], copy("test", &f.head)));
    let place = worker.parent().unwrap().to_owned();
    fs::write(worker.join("measured.txt"), "42 ms").unwrap();
    fs::write(worker.join(".tmp-results.csv"), "1,2").unwrap();
    // The name of a record beside the trees, but in a tree.
    fs::write(worker.join("life.json"), "{}").unwrap();
    fs::write(test.join("run.log"), "failed").unwrap();
    fs::write(place.join("notes"), "seen twice").unwrap();
    fs::write(worker.join("tmp/scratch"), "scratch").unwrap();
    std::os::unix::fs::symlink(worker.join("src"), worker.join("link")).unwrap();
    let large = fs::File::create(worker.join("large")).unwrap();
    large.set_len((10 << 20) + 1).unwrap();
    f.free(KEY, turn("impl"));
    f.free(&format!("{KEY}=test"), turn("test"));

    let removed = f.ok(&["remove", KEY], Value::Null);
    assert!(!place.exists());
    assert_eq!(removed["salvage"], Value::Null);
    let kept = &removed["kept"];
    assert_eq!(
        kept["files"],
        json!([
            "demo#12/.tmp-results.csv",
            "demo#12/life.json",
            "demo#12/measured.txt",
            "demo#12-test/run.log",
            "notes"
        ])
    );
    assert_eq!(kept["left"], json!(["demo#12/large", "demo#12/link"]));
    let to = dir(kept);
    assert_eq!(to.parent().unwrap(), f.root.join("work/salvage"));
    for (name, text) in [
        ("demo#12/.tmp-results.csv", "1,2"),
        ("demo#12/life.json", "{}"),
        ("demo#12/measured.txt", "42 ms"),
        ("demo#12-test/run.log", "failed"),
        ("notes", "seen twice"),
    ] {
        assert_eq!(fs::read_to_string(to.join(name)).unwrap(), text);
    }
}

#[test]
fn removal_keeps_no_file_of_landed_work_unless_the_forge_is_silent() {
    for offline in [false, true] {
        let f = Fixture::new();
        let worker = f.topic();
        fs::write(worker.join("measured.txt"), "42 ms").unwrap();
        f.free(KEY, turn("impl"));
        land_topic(&f);
        if offline {
            f.disconnect();
        }
        let removed = f.ok(&["remove", KEY], Value::Null);
        assert_eq!(removed.get("kept").is_some(), offline, "{removed}");
        assert_eq!(f.root.join("work/salvage").exists(), offline);
    }
}

fn land_topic(f: &Fixture) {
    let land = ["merge", "--no-ff", "-m", "land", "topic"];
    f.git.run(&f.seed, with_identity(&land)).unwrap();
    f.git.run(&f.seed, ["push", "origin", "main"]).unwrap();
}

/// The branch landed, but the checkout stands at a pushed commit that did not.
#[test]
fn removal_keeps_the_files_of_a_follow_up_that_did_not_land() {
    let f = Fixture::new();
    let worker = f.topic();
    let src = worker.join("src");
    fs::write(worker.join("measured.txt"), "42 ms").unwrap();
    land_topic(&f);
    f.git.run(&src, ["checkout", "--detach"]).unwrap();
    commit(&f.git, &src, "more", "more", "follow-up");
    f.git
        .run(&src, ["push", "origin", "HEAD:refs/heads/follow-up"])
        .unwrap();
    f.free(KEY, turn("impl"));
    let removed = f.ok(&["remove", KEY], Value::Null);
    assert_eq!(removed["kept"]["files"], json!(["demo#12/measured.txt"]));
}
