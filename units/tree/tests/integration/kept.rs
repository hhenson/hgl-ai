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

#[test]
fn a_stash_in_one_task_is_not_seen_in_another() {
    let f = Fixture::new();
    let (first, second) = two_tasks(&f);
    fs::write(first.join("README"), "mine\n").unwrap();
    for args in [&["stash"][..], &["stash", "push", "-m", "keep this"]] {
        let refused = f.git.output(&first, with_identity(args)).unwrap();
        assert!(!refused.ok, "{refused:?}");
        assert!(
            refused.stderr.contains("git stash is refused"),
            "{refused:?}"
        );
        assert_eq!(fs::read_to_string(first.join("README")).unwrap(), "mine\n");
    }
    for src in [&first, &second] {
        assert_eq!(stashed(&f, src), "");
    }
    assert!(!f.git.output(&second, ["stash", "pop"]).unwrap().ok);
    assert_eq!(
        fs::read_to_string(second.join("README")).unwrap(),
        "hello\n"
    );
    // Other refs move as before.
    commit(&f.git, &first, "README", "mine\n", "work");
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
        fs::write(first.join("README"), text).unwrap();
        let unhooked = ["-c", "core.hooksPath=/dev/null", "stash"];
        f.git.run(&first, with_identity(&unhooked)).unwrap();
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
        json!(["demo#12/measured.txt", "demo#12-test/run.log", "notes"])
    );
    assert_eq!(kept["left"], json!(["demo#12/large", "demo#12/link"]));
    let to = dir(kept);
    assert_eq!(to.parent().unwrap(), f.root.join("work/salvage"));
    for (name, text) in [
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
        let land = ["merge", "--no-ff", "-m", "land", "topic"];
        f.git.run(&f.seed, with_identity(&land)).unwrap();
        f.git.run(&f.seed, ["push", "origin", "main"]).unwrap();
        if offline {
            f.disconnect();
        }
        let removed = f.ok(&["remove", KEY], Value::Null);
        assert_eq!(removed.get("kept").is_some(), offline, "{removed}");
        assert_eq!(f.root.join("work/salvage").exists(), offline);
    }
}
