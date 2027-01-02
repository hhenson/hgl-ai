#![cfg(feature = "integration")]
use hgl_ai_tree::{
    Git,
    testing::{self, commit},
};
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::OnceLock,
};

#[path = "live/exact_worker.rs"]
mod exact_worker;
#[path = "live/kept.rs"]
mod kept;
#[path = "live/life.rs"]
mod life;
#[path = "live/reading.rs"]
mod reading;
#[path = "live/recover.rs"]
mod recover;
#[path = "live/submodules.rs"]
mod submodules;
#[path = "live/train.rs"]
mod train;
#[path = "live/ways.rs"]
mod ways;

const KEY: &str = "host-a=demo=12";
const ID: &str = "20261219-090500-ab12cd";
fn task() -> Value {
    json!({"repo":"demo","issue":12})
}
fn turn(role: &str) -> Value {
    json!({"kind":"turn","seat":{"kind":"worker","role":role,"repo":"demo","issue":12},"turn":format!("20261219T103000Z-{role}")})
}
fn build() -> Value {
    json!({"kind":"build","build":ID})
}
fn make() -> Value {
    json!({"task":task(),"create":{"kind":"implement","title":"Fix","delivery":{"seq":3,"stream_created":42}},"user":turn("impl")})
}
fn copy(purpose: &str, at: &str) -> Value {
    json!({"task":task(),"purpose":purpose,"user":turn(purpose),"at":at})
}
/// The built program: `bin/tree` beside the pack's `tests/`, else Cargo's. A pack
/// without it fails; it never falls back to the build that made it.
fn binary() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().unwrap();
    if dir.ends_with("tests") {
        return dir.parent().unwrap().join("bin/tree");
    }
    env!("CARGO_BIN_EXE_tree").into()
}
/// A Git lock past the age guard: stale also where the host hides other users' processes.
/// While the returned file is open, the lock has a holder.
fn old_lock(path: &Path) -> fs::File {
    let file = fs::File::create(path).unwrap();
    file.set_modified(std::time::UNIX_EPOCH).unwrap();
    file
}
fn dir(v: &Value) -> PathBuf {
    PathBuf::from(v["dir"].as_str().unwrap())
}

// Keep the template in memory so its setup directory is cleaned up before any
// fixture uses it. Each restore writes fresh files, including the Git objects.
struct Seed {
    directories: Vec<PathBuf>,
    files: Vec<(PathBuf, Vec<u8>, fs::Permissions)>,
    base: String,
    head: String,
}
impl Seed {
    fn capture() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let git = testing::git(&root);
        let (_, seed) = testing::remote(&git, &root, "demo");
        git.run(&seed, ["checkout", "-b", "topic"]).unwrap();
        let head = commit(&git, &seed, "topic", "here", "topic");
        git.run(&seed, ["push", "origin", "topic"]).unwrap();
        git.run(&seed, ["checkout", "main"]).unwrap();
        let base = commit(&git, &seed, "base", "there", "base");
        git.run(&seed, ["push", "origin", "main"]).unwrap();
        let mut snapshot = Self {
            directories: Vec::new(),
            files: Vec::new(),
            base,
            head,
        };
        for path in ["demo.git", "demo-seed"] {
            snapshot.capture_dir(&root, Path::new(path));
        }
        snapshot
    }

    fn capture_dir(&mut self, root: &Path, relative: &Path) {
        self.directories.push(relative.to_owned());
        for entry in fs::read_dir(root.join(relative)).unwrap() {
            let entry = entry.unwrap();
            let path = relative.join(entry.file_name());
            let metadata = entry.path().symlink_metadata().unwrap();
            if metadata.is_dir() {
                self.capture_dir(root, &path);
            } else {
                assert!(metadata.is_file(), "unexpected seed entry: {path:?}");
                self.files.push((
                    path,
                    fs::read(entry.path()).unwrap(),
                    metadata.permissions(),
                ));
            }
        }
    }

    fn restore(&self, root: &Path) {
        for directory in &self.directories {
            fs::create_dir(root.join(directory)).unwrap();
        }
        for (relative, bytes, permissions) in &self.files {
            let path = root.join(relative);
            fs::write(&path, bytes).unwrap();
            fs::set_permissions(&path, permissions.clone()).unwrap();
        }
    }
}

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    git: Git,
    seed: PathBuf,
    base: String,
    head: String,
}
impl Fixture {
    fn new() -> Self {
        static SEED: OnceLock<Seed> = OnceLock::new();
        let snapshot = SEED.get_or_init(Seed::capture);
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        snapshot.restore(&root);
        let git = testing::git(&root);
        let seed = root.join("demo-seed");
        let origin = root.join("demo.git");
        git.run(
            &seed,
            ["remote", "set-url", "origin", origin.to_str().unwrap()],
        )
        .unwrap();
        fs::write(
            root.join("host.toml"),
            format!(
                "[tree]\nhost='host-a'\nwork_root='{0}/work'\nclone_url='{0}/{{repo}}.git'\n",
                root.display()
            ),
        )
        .unwrap();
        Self {
            _temp: temp,
            root,
            git,
            seed,
            base: snapshot.base.clone(),
            head: snapshot.head.clone(),
        }
    }
    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(binary());
        cmd.env("HGL_AI_HOST_FILE", self.root.join("host.toml"))
            .env("GIT_CONFIG_GLOBAL", self.root.join("gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .arg("tree")
            .args(args)
            .arg("--json");
        cmd
    }
    fn call(&self, args: &[&str], request: Value) -> (i32, Value) {
        let mut cmd = self.command(args);
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        if !request.is_null() {
            cmd.args(["--request", "-"]).stdin(Stdio::piped());
        }
        let mut child = cmd.spawn().unwrap();
        if let Some(mut input) = child.stdin.take() {
            write!(input, "{request}").unwrap();
        }
        let out = child.wait_with_output().unwrap();
        let v = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|_| panic!("{args:?} {}", String::from_utf8_lossy(&out.stderr)));
        (out.status.code().unwrap(), v)
    }
    fn ok(&self, args: &[&str], request: Value) -> Value {
        let (code, v) = self.call(args, request);
        assert_eq!(code, 0, "{args:?} {v}");
        v
    }
    fn err(&self, args: &[&str], request: Value, reason: &str) {
        let (code, v) = self.call(args, request);
        assert_eq!(code, 1, "{args:?} {v}");
        assert_eq!(v["code"], reason, "{v}");
    }
    fn free(&self, key: &str, user: Value) -> Value {
        self.ok(&["free"], json!({"key":key,"user":user}))["freed"].clone()
    }
    fn topic(&self) -> PathBuf {
        let mut req = make();
        req["create"]["branch"] = "topic".into();
        dir(&self.ok(&["make"], req))
    }
    fn delete_topic(&self) {
        self.git
            .run(&self.seed, ["push", "origin", "--delete", "topic"])
            .unwrap();
    }
    /// Rebase the topic branch, so that no branch on the forge holds `head`.
    fn rebase_topic(&self) -> String {
        self.git
            .run(&self.seed, ["checkout", "-B", "topic", "main"])
            .unwrap();
        let head = commit(&self.git, &self.seed, "topic", "rebased", "topic");
        self.git
            .run(&self.seed, ["push", "--force", "origin", "topic"])
            .unwrap();
        head
    }
    fn disconnect(&self) {
        fs::rename(self.root.join("demo.git"), self.root.join("offline")).unwrap();
    }
    fn merge(&self) -> Value {
        json!({"head":self.head,"base":self.base})
    }
    fn gate(&self) -> Value {
        json!({"task":task(),"purpose":"gate","user":build(),"merge":self.merge()})
    }
    fn head(&self, dir: &Path) -> String {
        self.git
            .run(&dir.join("src"), ["rev-parse", "HEAD"])
            .unwrap()
            .trim()
            .to_owned()
    }
}

#[test]
fn simultaneous_fixtures_have_independent_remotes_and_checkouts() {
    let first = Fixture::new();
    let second = Fixture::new();
    assert_eq!(first.head, second.head);
    assert_eq!(first.base, second.base);

    let first_topic = first.rebase_topic();
    assert_ne!(first_topic, second.head);
    assert_eq!(first.head(&first.topic()), first_topic);
    assert_eq!(second.head(&second.topic()), second.head);
    assert_eq!(
        fs::read_to_string(first.seed.join("topic")).unwrap(),
        "rebased"
    );
    assert!(!second.seed.join("topic").exists());

    first.delete_topic();
    let first_origin = first.root.join("demo.git");
    let second_origin = second.root.join("demo.git");
    let resolve_topic = ["rev-parse", "--verify", "refs/heads/topic"];
    assert!(!first.git.output(&first_origin, resolve_topic).unwrap().ok);
    assert_eq!(
        second
            .git
            .run(&second_origin, resolve_topic)
            .unwrap()
            .trim(),
        second.head
    );

    first.disconnect();
    let remote = ["ls-remote", "--exit-code", "origin", "refs/heads/topic"];
    assert!(!first.git.output(&first.seed, remote).unwrap().ok);
    assert_eq!(
        second.git.run(&second.seed, remote).unwrap().trim(),
        format!("{}\trefs/heads/topic", second.head)
    );

    let first_root = first.root.clone();
    drop(first);
    assert!(!first_root.exists());
    assert!(second_origin.is_dir());
}

#[test]
fn one_place_across_turns_and_builds() {
    let f = Fixture::new();
    let first = f.ok(&["make"], make());
    assert_eq!(first["key"], KEY);
    let root = dir(&first);
    assert_eq!(root.file_name().unwrap(), "demo-12");
    assert_eq!(first["file"]["notes_stream"], 42);
    assert_eq!(first["file"]["created_stream"], 42);
    assert!(first["file"].get("seat").is_none());
    assert_eq!(f.ok(&["make"], make())["reused"], true);
    let mut next = make();
    next["user"] = build();
    f.err(&["make"], next.clone(), "in-use");
    f.err(&["free"], json!({"key":KEY,"user":build()}), "in-use");
    f.err(&["remove", KEY], Value::Null, "in-use");
    f.err(&["set-branch", KEY, "q12-fix"], Value::Null, "in-use");
    assert_eq!(f.ok(&["list"], Value::Null)[0]["user"], turn("impl"));
    assert_eq!(f.free(KEY, turn("impl")), true);
    assert_eq!(f.free(KEY, turn("impl")), false);
    // A turn that writes gets the one tree, and only where that stands.
    let writer = |at: &str| json!({"task":task(),"user":turn("impl"),"at":at});
    f.err(&["make"], writer(&f.head), "not-at-head");
    let mut elsewhere = writer(&f.head);
    elsewhere["user"] = build();
    f.err(&["make"], elsewhere, "not-at-head");
    let edit = root.join("src/draft");
    fs::write(&edit, "draft").unwrap();
    f.err(&["make"], writer(&f.base), "not-clean");
    f.err(&["set-branch", KEY, "q12-fix"], Value::Null, "not-clean");
    f.err(&["remove", KEY], Value::Null, "not-on-forge");
    fs::remove_file(edit).unwrap();
    assert_eq!(dir(&f.ok(&["make"], writer(&f.base))), root);
    f.free(KEY, turn("impl"));
    assert_eq!(dir(&f.ok(&["make"], next)), root);
    f.err(&["copy"], copy("test", &f.head), "in-use");
    f.free(KEY, build());
    f.git
        .run(&root.join("src"), ["checkout", "-b", "new-name"])
        .unwrap();
    f.git
        .run(&root.join("src"), ["push", "origin", "new-name"])
        .unwrap();
    // A previous writer stopped before renaming its private file.
    let stale = root.join("task.json.tmp");
    fs::write(&stale, "incomplete").unwrap();
    f.ok(&["set-branch", KEY, "new-name"], Value::Null);
    assert_eq!(fs::read_to_string(stale).unwrap(), "incomplete");
    assert_eq!(
        f.ok(&["list", "--local"], Value::Null)[0]["branch"],
        "new-name"
    );
}

#[test]
fn set_branch_request_mends_active_holders_copy_and_keeps_claim() {
    let f = Fixture::new();
    let mut wrong = make();
    wrong["create"]["branch"] = "q12-assign".into();
    let made = f.ok(&["make"], wrong);
    let root = dir(&made);
    assert_eq!(made["file"]["branch"], "q12-assign");

    // Existing copy on a wrong branch still refuses `make` with a differing `create.branch`
    // (`checkout.rs` BranchBlocked), while opening without `create.branch` gives the copy so
    // round end can mend it while holding its claim.
    f.free(KEY, turn("impl"));
    let mut claimed_make = make();
    claimed_make["create"]["branch"] = "v3/q12-task".into();
    f.err(&["make"], claimed_make.clone(), "not-clean");
    let opened = f.ok(&["make"], make());
    assert_eq!(opened["reused"], true);
    assert_eq!(opened["file"]["branch"], "q12-assign");

    // Round end pushes to the claimed branch and switches the clean copy to it while still holding the claim.
    f.git
        .run(&root.join("src"), ["checkout", "-b", "v3/q12-task"])
        .unwrap();
    f.git
        .run(&root.join("src"), ["push", "origin", "v3/q12-task"])
        .unwrap();

    // Direct CLI, omitted user, and a different user are all refused `in-use` with `holder`.
    let active = turn("impl");
    let (code, direct) = f.call(&["set-branch", KEY, "v3/q12-task"], Value::Null);
    assert_eq!(
        (code, &direct["code"], &direct["holder"]),
        (1, &json!("in-use"), &active)
    );
    let (code, omitted) = f.call(
        &["set-branch"],
        json!({"key": KEY, "branch": "v3/q12-task"}),
    );
    assert_eq!(
        (code, &omitted["code"], &omitted["holder"]),
        (1, &json!("in-use"), &active)
    );
    let (code, other) = f.call(
        &["set-branch"],
        json!({"key": KEY, "branch": "v3/q12-task", "user": turn("review")}),
    );
    assert_eq!(
        (code, &other["code"], &other["holder"]),
        (1, &json!("in-use"), &active)
    );

    // Dirty checkout refuses `not-clean` even for the active holder, and keeps the claim.
    let draft = root.join("src/draft");
    fs::write(&draft, "draft").unwrap();
    f.err(
        &["set-branch"],
        json!({"key": KEY, "branch": "v3/q12-task", "user": active}),
        "not-clean",
    );
    fs::remove_file(draft).unwrap();
    assert_eq!(f.ok(&["list", "--no-size"], Value::Null)[0]["user"], active);

    // Active holder succeeds, registers the claimed branch, and keeps its claim throughout.
    let set = f.ok(
        &["set-branch"],
        json!({"key": KEY, "branch": "v3/q12-task", "user": active}),
    );
    assert_eq!(set, json!({"key": KEY, "branch": "v3/q12-task"}));
    let listed = f.ok(&["list", "--no-size"], Value::Null);
    assert_eq!(listed[0]["branch"], "v3/q12-task");
    assert_eq!(listed[0]["user"], active);
    assert_eq!(f.free(KEY, active), true);

    // Subsequent `make` with the claimed `create.branch` now succeeds directly.
    let after = f.ok(&["make"], claimed_make);
    assert_eq!(after["reused"], true);
    assert_eq!(after["file"]["branch"], "v3/q12-task");
}

/// hgl-ai#3756: a shared clone stores the host file's `clone_url`, so a fetch in a task
/// tree with no global Git configuration reads the forge, also after the clone held
/// another address.
#[test]
fn a_fetch_without_global_git_configuration_reads_the_forge() {
    let f = Fixture::new();
    let (mirror, mirror_seed) = testing::remote(&f.git, &f.root.join("mirror"), "demo");
    let plain = Git::isolated(Path::new("/dev/null"));
    let clone = f.root.join("work/clones/demo");
    let forge = f.root.join("demo.git").display().to_string();
    let stored = || {
        let args = ["config", "--local", "--get", "remote.origin.url"];
        plain.run(&clone, args).unwrap().trim().to_owned()
    };
    let src = dir(&f.ok(&["make"], make())).join("src");
    assert_eq!(stored(), forge);

    f.git
        .run(
            &clone,
            ["remote", "set-url", "origin", mirror.to_str().unwrap()],
        )
        .unwrap();
    let mut other = make();
    other["task"]["issue"] = 13.into();
    other["user"]["seat"]["issue"] = 13.into();
    f.ok(&["make"], other);
    assert_eq!(stored(), forge);

    let on_forge = commit(&f.git, &f.seed, "forge", "forge", "forge");
    f.git.run(&f.seed, ["push", "origin", "main"]).unwrap();
    let on_mirror = commit(&f.git, &mirror_seed, "mirror", "mirror", "mirror");
    f.git.run(&mirror_seed, ["push", "origin", "main"]).unwrap();
    assert_ne!(on_forge, on_mirror);
    plain.run(&src, ["fetch", "--quiet", "origin"]).unwrap();
    let main = plain
        .run(&src, ["rev-parse", "refs/remotes/origin/main"])
        .unwrap();
    assert_eq!(main.trim(), on_forge);
}

#[test]
fn concurrent_claims_have_one_winner() {
    let f = Fixture::new();
    let barrier = std::sync::Barrier::new(2);
    let take = |u: Value| {
        let mut req = make();
        req["user"] = u;
        barrier.wait();
        f.call(&["make"], req)
    };
    std::thread::scope(|s| {
        let a = s.spawn(|| take(turn("impl")));
        let b = s.spawn(|| take(build()));
        let mut replies = [a.join().unwrap(), b.join().unwrap()];
        replies.sort_by_key(|r| r.0);
        assert_eq!(replies[0].0, 0, "{replies:?}");
        assert_eq!(replies[1].1["code"], "in-use");
        let winner = &f.ok(&["list"], Value::Null)[0]["user"];
        let id = winner["build"]
            .as_str()
            .or(winner["turn"].as_str())
            .unwrap();
        assert!(
            replies[1].1["error"].as_str().unwrap().contains(id),
            "{replies:?}"
        );
    });
    assert_eq!(f.ok(&["list"], Value::Null).as_array().unwrap().len(), 1);
}

#[test]
fn simultaneous_retries_share_a_claim() {
    let f = Fixture::new();
    let barrier = std::sync::Barrier::new(2);
    let take = || {
        barrier.wait();
        f.ok(&["copy"], copy("debug", &f.head))
    };
    std::thread::scope(|s| {
        let a = s.spawn(take);
        let b = s.spawn(take);
        let (a, b) = (a.join().unwrap(), b.join().unwrap());
        assert_eq!(a["dir"], b["dir"]);
        assert_ne!(a["reused"], b["reused"]);
        assert_eq!(f.head(&dir(&a)), f.head);
    });
    assert_eq!(f.free(&format!("{KEY}=debug"), turn("debug")), true);
}

#[test]
fn a_copy_drops_read_only_cmake_output_and_leaves_the_primary_intact() {
    use std::os::unix::fs::PermissionsExt;

    let f = Fixture::new();
    let worker = dir(&f.ok(&["make"], make()));
    let cpp = worker.join("build/cpp");
    let readonly = cpp.join("_deps/readonly");
    fs::create_dir_all(&readonly).unwrap();
    fs::write(cpp.join("CMakeCache.txt"), "paths").unwrap();
    fs::write(readonly.join("header.h"), "original").unwrap();
    fs::set_permissions(&readonly, fs::Permissions::from_mode(0o555)).unwrap();

    let test = dir(&f.ok(&["copy"], copy("test", &f.head)));
    assert!(!test.join("build/cpp").try_exists().unwrap());
    let mode = fs::metadata(&readonly).unwrap().permissions().mode();
    fs::set_permissions(&readonly, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(mode & 0o777, 0o555);
    assert_eq!(
        fs::read_to_string(cpp.join("CMakeCache.txt")).unwrap(),
        "paths"
    );
    assert_eq!(
        fs::read_to_string(readonly.join("header.h")).unwrap(),
        "original"
    );
}

#[test]
fn a_copy_with_a_root_marker_starts_without_output_or_its_roots_record() {
    let f = Fixture::new();
    let worker = dir(&f.ok(&["make"], make()));
    fs::write(worker.join("build/CMakeCache.txt"), "paths").unwrap();
    fs::write(worker.join("build/out"), "original").unwrap();
    fs::write(worker.join("tmp/build-generation"), "roots").unwrap();

    let test = dir(&f.ok(&["copy"], copy("test", &f.head)));
    assert!(fs::read_dir(test.join("build")).unwrap().next().is_none());
    assert!(!test.join("tmp/build-generation").try_exists().unwrap());
    assert!(worker.join("build/CMakeCache.txt").is_file());
    assert!(worker.join("tmp/build-generation").is_file());
}

/// The builder starts cold without a record, so a missing one stops no copy. A record
/// without its output is not copied.
#[test]
fn a_copy_takes_no_roots_record_that_it_cannot_use() {
    let f = Fixture::new();
    let worker = dir(&f.ok(&["make"], make()));
    let record = worker.join("tmp/build-generation");
    fs::write(worker.join("build/out"), "original").unwrap();
    fs::create_dir(worker.join("build/cpp")).unwrap();
    fs::write(worker.join("build/cpp/.ninja_deps"), "paths").unwrap();
    let test = dir(&f.ok(&["copy"], copy("test", &f.head)));
    assert!(test.join("build/out").is_file());
    assert!(!test.join("tmp/build-generation").exists());
    // It names the sources of the primary tree.
    assert!(!test.join("build/cpp").exists());
    assert!(worker.join("build/cpp/.ninja_deps").is_file());
    // Not a regular file.
    fs::create_dir(&record).unwrap();
    let debug = dir(&f.ok(&["copy"], copy("debug", &f.head)));
    assert!(debug.join("build/out").is_file());
    assert!(!debug.join("tmp/build-generation").exists());
    // No output.
    fs::remove_dir(&record).unwrap();
    fs::write(&record, "roots").unwrap();
    fs::remove_dir_all(worker.join("build")).unwrap();
    let gate = dir(&f.ok(&["copy"], f.gate()));
    assert!(gate.join("build").is_dir());
    assert!(!gate.join("tmp/build-generation").exists());
}

/// The valid start of a damaged record must not pass for the record, nor one behind a link
/// for that of this output.
#[test]
fn a_copy_takes_neither_a_part_of_a_roots_record_nor_another_s() {
    let f = Fixture::new();
    let worker = dir(&f.ok(&["make"], make()));
    let tmp = worker.join("tmp");
    let name = "build-generation";
    fs::write(worker.join("build/out"), "original").unwrap();
    let mut damaged = b"{}".to_vec();
    damaged.resize(1 << 20, b' ');
    damaged.extend(b"more");
    fs::write(tmp.join(name), &damaged).unwrap();
    let test = dir(&f.ok(&["copy"], copy("test", &f.head)));
    assert!(test.join("build/out").is_file());
    assert!(fs::read(test.join("tmp").join(name)).unwrap() == damaged);

    let other = f.root.join("other");
    fs::create_dir(&other).unwrap();
    fs::write(other.join(name), "roots").unwrap();
    fs::remove_dir_all(&tmp).unwrap();
    std::os::unix::fs::symlink(&other, &tmp).unwrap();
    let debug = dir(&f.ok(&["copy"], copy("debug", &f.head)));
    assert!(debug.join("build/out").is_file());
    assert!(!debug.join("tmp").join(name).exists());
}

#[test]
fn copies_are_isolated_and_retired_together() {
    let f = Fixture::new();
    let worker = dir(&f.ok(&["make"], make()));
    fs::write(worker.join("build/out"), "original").unwrap();
    let roots = "tmp/build-generation";
    fs::write(worker.join(roots), "roots").unwrap();
    let mut dirs = vec![];
    for name in ["test", "debug"] {
        let c = f.ok(&["copy"], copy(name, &f.head));
        let key = format!("{KEY}={name}");
        assert_eq!(c["key"], key);
        let path = dir(&c);
        assert_eq!(path.parent(), worker.parent());
        assert_eq!(f.head(&path), f.head);
        assert_eq!(
            fs::read_to_string(path.join("build/out")).unwrap(),
            "original"
        );
        assert_eq!(fs::read_to_string(path.join(roots)).unwrap(), "roots");
        fs::write(path.join("build/out"), "own").unwrap();
        fs::write(path.join(roots), "own roots").unwrap();
        f.free(&key, turn(name));
        let again = f.ok(&["copy"], copy(name, &f.base));
        assert_eq!(again["reused"], true);
        assert_eq!(dir(&again), path);
        assert_eq!(f.head(&path), f.base);
        assert_eq!(fs::read_to_string(path.join("build/out")).unwrap(), "own");
        assert_eq!(fs::read_to_string(path.join(roots)).unwrap(), "own roots");
        f.free(&key, turn(name));
        dirs.push(path);
    }
    f.free(KEY, turn("impl"));
    commit(&f.git, &f.seed, "moved", "x", "main advances");
    f.git.run(&f.seed, ["push", "origin", "main"]).unwrap();
    let gate = dir(&f.ok(&["copy"], f.gate()));
    for file in ["base", "topic"] {
        assert!(gate.join("src").join(file).is_file());
    }
    assert!(!gate.join("src/moved").exists());
    assert_eq!(f.ok(&["list"], Value::Null).as_array().unwrap().len(), 4);
    f.err(&["remove", KEY], Value::Null, "in-use");
    fs::write(gate.join("src/aborted"), "left by gate").unwrap();
    f.free(&format!("{KEY}=gate"), build());
    let scratch = worker.parent().unwrap().join("logs");
    fs::write(&scratch, "run").unwrap();
    for path in dirs.iter().chain([&worker]) {
        let src = path.join("src");
        let private = commit(
            &f.git,
            &src,
            "local",
            path.file_name().unwrap().to_str().unwrap(),
            "unpublished",
        );
        f.err(&["remove", KEY], Value::Null, "not-on-forge");
        assert!(gate.exists() && scratch.exists());
        assert_eq!(f.head(path), private);
        f.git
            .run(
                &src,
                [
                    "push",
                    "origin",
                    &format!(
                        "HEAD:refs/heads/probe-{}",
                        path.file_name().unwrap().to_string_lossy()
                    ),
                ],
            )
            .unwrap();
    }
    let removed = f.ok(&["remove", KEY], Value::Null);
    assert_eq!(removed["marked"], true);
    assert_eq!(removed["salvage"], Value::Null);
    assert_eq!(removed["trees"].as_array().unwrap().len(), 3);
    assert!(!worker.parent().unwrap().exists());
    assert_eq!(f.ok(&["list"], Value::Null), json!([]));
    f.err(&["remove", KEY], Value::Null, "gone");
    f.err(&["make"], make(), "removed");
    f.err(&["copy"], f.gate(), "removed");
    assert_eq!(f.free(KEY, turn("impl")), false);
}

#[test]
fn a_review_moves_the_task_tree_only_until_a_writer_has_it() {
    let f = Fixture::new();
    let mut req = json!({"task": task(), "user": build(), "create": {
        "kind":"pull-request", "branch":"topic", "verdict_heads":[f.head]
    }});
    let built = f.ok(&["make"], req.clone());
    let path = dir(&built);
    assert_eq!(built["pushed_pr_head"], f.head);
    assert_eq!(f.head(&path), f.head);
    fs::write(path.join("build/out"), "warm").unwrap();
    f.free(KEY, build());
    let review = json!({"task":task(), "user":turn("review"), "at":f.base});
    assert_eq!(dir(&f.ok(&["make"], review.clone())), path);
    assert_eq!(f.head(&path), f.base);
    f.free(KEY, turn("review"));
    // Stop after branch checkout but before publishing the worker record.
    let src = path.join("src");
    f.git
        .run(&src, ["checkout", "--no-track", "-b", "topic", &f.head])
        .unwrap();
    let mut old: Value =
        serde_json::from_slice(&fs::read(path.join("task.json")).unwrap()).unwrap();
    old["stamp"] = json!({"round":1});
    old["earlier_fetched"] = true.into();
    old["conflicts"] = json!(["stale"]);
    old["sessions"] = json!({"runtime":"saved"});
    fs::write(path.join("task.json"), old.to_string()).unwrap();
    req["user"] = turn("impl");
    req["create"]["delivery"] = json!({"seq":7,"stream_created":81});
    let worker = f.ok(&["make"], req.clone());
    let file = &worker["file"];
    assert_eq!(file["review"], false);
    assert_eq!(file["base"], "origin/main");
    assert_eq!(file["main"], f.base);
    assert_eq!(file["start"], f.head);
    assert_eq!(file["seq"], 7);
    assert_eq!(file["notes_stream"], 81);
    assert_eq!(file["created_stream"], 81);
    assert_eq!(file["sessions"], old["sessions"]);
    for name in [
        "head",
        "stamp",
        "earlier_fetched",
        "conflicts",
        "local_branch",
    ] {
        assert!(file.get(name).is_none(), "{file}");
    }
    assert_eq!(
        f.git
            .run(&src, ["rev-parse", "--symbolic-full-name", "@{u}"])
            .unwrap()
            .trim(),
        "refs/remotes/origin/topic"
    );
    req["create"]["delivery"]["seq"] = 8.into();
    assert_eq!(f.ok(&["make"], req)["file"]["seq"], 7);
    assert_eq!(dir(&worker), path);
    assert_eq!(worker["file"]["branch"], "topic");
    assert_eq!(f.head(&path), f.head);
    assert_eq!(fs::read_to_string(path.join("build/out")).unwrap(), "warm");
    f.free(KEY, turn("impl"));
    let read = dir(&f.ok(&["make"], review));
    assert_ne!(read, path);
    assert_eq!(f.head(&read), f.base);
    f.free(KEY, turn("review"));
    assert_eq!(f.head(&path), f.head);
    f.ok(&["remove", KEY], Value::Null);
}

#[test]
fn conversion_respects_a_live_branch_and_salvages_a_leftover() {
    let f = Fixture::new();
    let mut req = make();
    req["create"]["branch"] = "topic".into();
    let first = dir(&f.ok(&["make"], req.clone()));
    let review = json!({"task":{"repo":"demo","issue":13},"at":f.base,"user":turn("review")});
    let second = dir(&f.ok(&["make"], review));
    f.free("host-a=demo=13", turn("review"));
    let src = second.join("src");
    let leftover = commit(&f.git, &src, "draft", "private", "leftover");
    f.git.run(&src, ["branch", "topic@13", &leftover]).unwrap();
    f.git.run(&src, ["checkout", "--detach", &f.base]).unwrap();
    req["task"]["issue"] = 13.into();
    req["user"]["seat"]["issue"] = 13.into();
    let worker = f.ok(&["make"], req);
    assert_eq!(worker["file"]["local_branch"], "topic@13");
    assert_eq!(worker["file"]["branch"], "topic");
    assert_eq!(worker["file"]["seq"], 3);
    assert_eq!(f.head(&first), f.head);
    assert_eq!(f.head(&second), f.head);
    assert_eq!(
        f.git
            .run(&src, ["rev-parse", "--symbolic-full-name", "@{u}"])
            .unwrap()
            .trim(),
        "refs/remotes/origin/topic"
    );
    let bundle = fs::read_dir(f.root.join("work/salvage"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|x| x == "bundle"))
        .unwrap();
    let heads = f
        .git
        .run(&src, ["bundle", "list-heads", bundle.to_str().unwrap()])
        .unwrap();
    assert!(heads.contains(&leftover));
}

#[test]
fn worker_make_recovers_only_an_interrupted_create() {
    let f = Fixture::new();
    let dir = f.root.join("work/.tasks/demo-12/demo-12");
    for sub in ["tmp", "build"] {
        fs::create_dir_all(dir.join(sub)).unwrap();
    }
    let foreign = dir.join("handoff.md");
    fs::write(&foreign, "keep").unwrap();
    f.err(&["make"], make(), "bad-request");
    assert_eq!(fs::read_to_string(&foreign).unwrap(), "keep");
    fs::remove_file(foreign).unwrap();
    assert_eq!(f.ok(&["make"], make())["reused"], false);
    f.free(KEY, turn("impl"));
    let record = dir.join("task.json");
    fs::write(&record, "broken").unwrap();
    assert_ne!(f.call(&["make"], make()).0, 0);
    assert_eq!(fs::read_to_string(&record).unwrap(), "broken");
    fs::remove_file(&record).unwrap();
    let draft = dir.join("src/draft");
    fs::write(&draft, "keep").unwrap();
    assert_ne!(f.call(&["make"], make()).0, 0);
    assert_eq!(fs::read_to_string(&draft).unwrap(), "keep");
    fs::remove_file(draft).unwrap();
    let retry = f.ok(&["make"], make());
    assert_eq!(retry["reused"], false);
    assert_eq!(retry["file"]["seq"], 3);
    assert_eq!(f.head(&dir), f.base);
}

#[test]
fn copy_does_not_accept_a_legacy_review_as_its_commit() {
    let f = Fixture::new();
    for purpose in ["test", "debug"] {
        let mut req = json!({"purpose":purpose,"task":task(),"user":turn(purpose),
            "create":{"kind":"review","head":f.head,"base":"main"}});
        f.err(&["copy"], req.clone(), "bad-request");
        req["at"] = json!(f.head);
        f.err(&["copy"], req, "bad-request");
    }
    assert_eq!(f.ok(&["list"], Value::Null), json!([]));
}

#[test]
fn exact_review_and_main_build_only() {
    let f = Fixture::new();
    for role in ["review", "review-final"] {
        let mut req = make();
        req["user"] = turn(role);
        f.err(&["make"], req, "bad-request");
        for oid in [&f.head, &f.base] {
            let tree = f.ok(&["make"], json!({"task":task(),"user":turn(role),"at":oid}));
            assert_eq!(&f.head(&dir(&tree)), oid);
            f.free(KEY, turn(role));
        }
    }
    let main = json!({"kind":"main","repo":"demo","user":build()});
    for bad in [
        json!({"task":task()}),
        json!({"seat":"worker"}),
        json!({"user":turn("impl")}),
        json!({"user":{"kind":"run","run":ID}}),
        json!({"user":{"kind":"build","build":ID,"seat":turn("impl")["seat"]}}),
    ] {
        let mut req = main.clone();
        req.as_object_mut()
            .unwrap()
            .extend(bad.as_object().unwrap().clone());
        f.err(&["make"], req, "bad-request");
    }
    let made = f.ok(&["make"], main.clone());
    assert!(made.get("file").is_none());
    assert_eq!(made["key"], "host-a=demo");
    assert_eq!(f.head(&dir(&made)), f.base);
    f.free("host-a=demo", build());
    f.ok(&["remove", "host-a=demo"], Value::Null);
    f.ok(&["make"], main);
}

#[test]
fn make_and_gate_merge_only_full_commits_for_builds() {
    let f = Fixture::new();
    let mut req = make();
    req["merge"] = f.merge();
    f.err(&["make"], req.clone(), "bad-request");
    req["user"] = build();
    let mut both = req.clone();
    both["at"] = json!(f.head);
    f.err(&["make"], both, "bad-request");
    let made = f.ok(&["make"], req);
    assert!(dir(&made).join("src/topic").exists());
    f.free(KEY, build());
    let mut gate = f.gate();
    gate["merge"]["base"] = "main".into();
    f.err(&["copy"], gate, "bad-request");
    // An ordinary pushed gate head still permits a base off main.
    let mut gate = f.gate();
    gate["merge"] = json!({"head":f.base,"base":f.head});
    f.ok(&["copy"], gate);
    f.free(&format!("{KEY}=gate"), build());
    f.ok(&["remove", KEY], Value::Null);
}

#[test]
fn replay_requires_a_build_id_two_pushed_commits_and_a_base_on_main() {
    let f = Fixture::new();
    let worker = dir(&f.ok(&["make"], make()));
    let private = commit(&f.git, &worker.join("src"), "private", "draft", "private");
    // A later main must still reach the requested base. It is never merged instead.
    commit(&f.git, &f.seed, "newer", "new", "advance");
    f.git.run(&f.seed, ["push", "origin", "main"]).unwrap();
    for purpose in ["test", "debug"] {
        let mut req =
            json!({"purpose":purpose,"task":task(),"user":turn(purpose),"merge":f.merge()});
        f.err(&["copy"], req.clone(), "bad-request");
        req["from_build"] = ID.into();
        for field in ["head", "base"] {
            let mut wrong = req.clone();
            wrong["merge"][field] = json!(private);
            f.err(&["copy"], wrong, "not-clean");
        }
        let mut wrong = req.clone();
        wrong["merge"] = json!({"head":f.base,"base":f.head});
        f.err(&["copy"], wrong, "not-clean");
        let replay = f.ok(&["copy"], req);
        let src = dir(&replay).join("src");
        assert!(src.join("topic").exists() && src.join("base").exists());
        assert!(!src.join("newer").exists());
        let parents = f
            .git
            .run(&src, ["show", "-s", "--format=%P", "HEAD"])
            .unwrap();
        assert_eq!(parents.trim(), format!("{} {}", f.base, f.head));
        f.free(&format!("{KEY}={purpose}"), turn(purpose));
    }
    assert_eq!(f.head(&worker), private);
}

#[test]
fn debug_probe_deleted_after_free_does_not_hold_the_place() {
    let f = Fixture::new();
    let debug = dir(&f.ok(&["copy"], copy("debug", &f.base)));
    let src = debug.join("src");
    commit(&f.git, &src, "probe", "debug", "probe");
    f.git
        .run(&src, ["push", "origin", "HEAD:refs/heads/probe"])
        .unwrap();
    f.free(&format!("{KEY}=debug"), turn("debug"));
    f.git
        .run(&f.seed, ["push", "origin", "--delete", "probe"])
        .unwrap();
    assert_eq!(f.ok(&["remove", KEY], Value::Null)["salvage"], Value::Null);
    assert!(!debug.exists());
}

#[test]
fn closed_task_can_retire_after_branch_deletion() {
    let f = Fixture::new();
    let worker = f.topic();
    f.free(KEY, turn("impl"));
    f.delete_topic();
    assert_eq!(f.ok(&["remove", KEY], Value::Null)["marked"], true);
    assert!(!worker.exists());
}

/// hgl-ai#2634: the pull request closed, and its branch went, before the user gave the
/// tree back. The free could no longer prove a head that `make` or `copy` had proved.
#[test]
fn a_tree_freed_after_its_pull_request_closed_can_retire() {
    let replay = |f: &Fixture| {
        json!({"purpose":"debug","task":task(),"user":turn("debug"),
            "merge":f.merge(),"from_build":ID})
    };
    for role in ["review", "review-final", "test", "debug", "replay"] {
        let f = Fixture::new();
        let (tree, key, user) = match role {
            "review" | "review-final" => {
                let req = json!({"task":task(),"user":turn(role),"at":f.head});
                (f.ok(&["make"], req), KEY.to_owned(), turn(role))
            }
            "replay" => (
                f.ok(&["copy"], replay(&f)),
                format!("{KEY}=debug"),
                turn("debug"),
            ),
            _ => (
                f.ok(&["copy"], copy(role, &f.head)),
                format!("{KEY}={role}"),
                turn(role),
            ),
        };
        f.delete_topic();
        f.err(&["remove", KEY], Value::Null, "in-use");
        assert_eq!(f.free(&key, user), true);
        let removed = f.ok(&["remove", KEY], Value::Null);
        assert_eq!(removed["salvage"], Value::Null, "{role}");
        assert!(!dir(&tree).exists(), "{role}");
    }
}

/// hgl-ai#3056: the head that a tree stands at was proved, and a rebase then took it off
/// the forge. The tree still moves to the next commit.
#[test]
fn a_clean_tree_moves_on_after_its_branch_was_rebased() {
    let review = |at: &str| json!({"task":task(),"user":turn("review"),"at":at});
    for next in ["review", "debug", "implement"] {
        let f = Fixture::new();
        let (word, key, user, first) = match next {
            "debug" => ("copy", format!("{KEY}=debug"), "debug", copy(next, &f.head)),
            _ => ("make", KEY.to_owned(), "review", review(&f.head)),
        };
        let tree = dir(&f.ok(&[word], first));
        f.free(&key, turn(user));
        let head = f.rebase_topic();
        let moved = match next {
            "review" => dir(&f.ok(&["make"], review(&head))),
            "debug" => dir(&f.ok(&["copy"], copy(next, &head))),
            _ => f.topic(),
        };
        assert_eq!(moved, tree, "{next}");
        assert_eq!(f.head(&tree), head, "{next}");
    }
}

#[test]
fn a_rebase_does_not_let_a_reviewers_own_work_go() {
    for work in ["commit", "edit"] {
        let f = Fixture::new();
        let review = |at: &str| json!({"task":task(),"user":turn("review"),"at":at});
        let tree = dir(&f.ok(&["make"], review(&f.head)));
        let src = tree.join("src");
        if work == "commit" {
            commit(&f.git, &src, "draft", "keep", "private");
        } else {
            fs::write(src.join("draft"), "keep").unwrap();
        }
        let left = f.head(&tree);
        f.free(KEY, turn("review"));
        let head = f.rebase_topic();
        f.err(&["make"], review(&head), "not-clean");
        assert_eq!(f.head(&tree), left);
        assert_eq!(fs::read_to_string(src.join("draft")).unwrap(), "keep");
    }
}

#[test]
fn a_build_does_not_take_a_worker_tree_whose_head_left_the_forge() {
    let f = Fixture::new();
    let worker = f.topic();
    f.free(KEY, turn("impl"));
    f.delete_topic();
    let mut req = make();
    req["user"] = build();
    req["create"]["branch"] = "topic".into();
    f.err(&["make"], req, "not-clean");
    assert_eq!(f.head(&worker), f.head);
}

#[test]
fn a_build_of_the_working_tree_keeps_its_proof_past_the_close() {
    let f = Fixture::new();
    let worker = f.topic();
    f.disconnect();
    f.free(KEY, turn("impl"));
    fs::rename(f.root.join("offline"), f.root.join("demo.git")).unwrap();
    let at = json!({"task":task(),"user":build(),"at":f.head});
    assert_eq!(dir(&f.ok(&["make"], at)), worker);
    f.delete_topic();
    f.free(KEY, build());
    f.ok(&["remove", KEY], Value::Null);
    assert!(!worker.exists());
}

/// The clone's post-merge hook runs `script` in the checkout that merged.
fn post_merge(f: &Fixture, script: &str) {
    use std::os::unix::fs::PermissionsExt;
    let hook = f.root.join("work/clones/demo/hooks/post-merge");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    fs::write(&hook, format!("#!/bin/sh\n{script}\n")).unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn a_replay_that_a_hook_changed_is_not_kept_as_proved() {
    let commit = "git commit --quiet -m hooked";
    // The same parents, author and subject, with other content.
    let rewrite = "git update-ref HEAD $(git commit-tree $(git write-tree) \
        -p HEAD^1 -p HEAD^2 -m \"$(git show -s --format=%B)\")";
    for change in [commit, rewrite] {
        let f = Fixture::new();
        f.topic();
        f.free(KEY, turn("impl"));
        post_merge(
            &f,
            &format!("echo keep > hooked && git add hooked && {change}"),
        );
        let replay = json!({"purpose":"debug","task":task(),"user":turn("debug"),
            "merge":f.merge(),"from_build":ID});
        let debug = dir(&f.ok(&["copy"], replay));
        let src = debug.join("src");
        f.git
            .run(&src, ["cat-file", "-e", "HEAD:hooked"])
            .expect("the hook committed");
        if change == rewrite {
            let made = f
                .git
                .run(&src, ["show", "-s", "--format=%P %ae %s", "HEAD"])
                .unwrap();
            let (base, head) = (&f.base, &f.head);
            assert_eq!(
                made.trim(),
                format!(
                    "{base} {head} tree@example.invalid Review merge of {} onto {}",
                    &head[..12],
                    &base[..12]
                )
            );
        }
        let proof = debug.join("pushed-head.json");
        assert!(!proof.exists(), "make: {change}");
        f.free(&format!("{KEY}=debug"), turn("debug"));
        assert!(!proof.exists(), "free: {change}");
        f.err(&["remove", KEY], Value::Null, "not-on-forge");
        assert!(src.join("hooked").is_file());
        let saved = f.ok(&["remove", KEY, "--salvage"], Value::Null);
        assert!(saved["salvage"].is_string(), "{saved}");
    }
}

/// An exact merge made here, but of other commits than this replay names.
#[test]
fn a_replay_that_a_hook_moved_to_another_merge_is_not_kept_as_proved() {
    let f = Fixture::new();
    let replay = |purpose: &str, merge: Value| {
        json!({"purpose":purpose,"task":task(),"user":turn(purpose),
            "merge":merge,"from_build":ID})
    };
    let earlier = f.head(&dir(&f.ok(&["copy"], replay("test", f.merge()))));
    f.free(&format!("{KEY}=test"), turn("test"));
    let base = commit(&f.git, &f.seed, "newer", "new", "advance");
    f.git.run(&f.seed, ["push", "origin", "main"]).unwrap();
    post_merge(&f, &format!("git checkout --quiet --detach {earlier}"));
    let merge = json!({"head":f.head,"base":base});
    let debug = dir(&f.ok(&["copy"], replay("debug", merge)));
    assert_eq!(f.head(&debug), earlier);
    let proof = debug.join("pushed-head.json");
    assert!(!proof.exists(), "make");
    f.free(&format!("{KEY}=debug"), turn("debug"));
    assert!(!proof.exists(), "free");
    f.err(&["remove", KEY], Value::Null, "not-on-forge");
    let saved = f.ok(&["remove", KEY, "--salvage"], Value::Null);
    assert!(saved["salvage"].is_string(), "{saved}");
}

#[test]
fn salvage_saves_a_named_merge_whose_branch_went() {
    let f = Fixture::new();
    let replay = json!({"purpose":"debug","task":task(),"user":turn("debug"),
        "merge":f.merge(),"from_build":ID});
    let debug = dir(&f.ok(&["copy"], replay));
    let merged = f.head(&debug);
    f.git
        .run(
            &debug.join("src"),
            ["push", "origin", "HEAD:refs/heads/merged"],
        )
        .unwrap();
    f.free(&format!("{KEY}=debug"), turn("debug"));
    let review = json!({"task":task(),"user":turn("review"),"at":merged});
    assert_eq!(f.head(&dir(&f.ok(&["make"], review))), merged);
    f.git
        .run(&f.seed, ["push", "origin", "--delete", "merged"])
        .unwrap();
    f.free(KEY, turn("review"));
    let saved = f.ok(&["remove", KEY, "--salvage"], Value::Null);
    assert!(saved["salvage"].is_string(), "{saved}");
}

#[test]
fn a_published_local_tip_leaves_the_proof_of_a_closed_head() {
    let f = Fixture::new();
    let worker = f.topic();
    f.free(KEY, turn("impl"));
    let src = worker.join("src");
    f.git.run(&src, ["checkout", "--detach", &f.head]).unwrap();
    f.git.run(&src, ["branch", "-f", "topic", &f.base]).unwrap();
    let at = json!({"task":task(),"user":build(),"at":f.head});
    assert_eq!(dir(&f.ok(&["make"], at)), worker);
    f.delete_topic();
    f.free(KEY, build());
    f.ok(&["remove", KEY], Value::Null);
    assert!(!worker.exists());
}

#[test]
fn work_in_the_task_tree_holds_the_place_after_the_close() {
    for work in ["commit", "edit", "branch"] {
        let f = Fixture::new();
        // The implementor's tree has a local branch, which can move alone.
        let (user, tree) = if work == "branch" {
            (turn("impl"), f.topic())
        } else {
            let review = json!({"task":task(),"user":turn("review"),"at":f.head});
            (turn("review"), dir(&f.ok(&["make"], review)))
        };
        let src = tree.join("src");
        if work == "edit" {
            fs::write(src.join("draft"), "keep").unwrap();
        } else {
            commit(&f.git, &src, "draft", "keep", "private");
        }
        if work == "branch" {
            f.git.run(&src, ["checkout", "--detach", &f.head]).unwrap();
        }
        f.delete_topic();
        f.free(KEY, user);
        f.err(&["remove", KEY], Value::Null, "not-on-forge");
        assert!(src.is_dir(), "{work}");
        let saved = f.ok(&["remove", KEY, "--salvage"], Value::Null);
        assert!(saved["salvage"].is_string(), "{work}: {saved}");
    }
}

#[test]
fn gate_merge_and_replays_can_retire_after_branch_deletion() {
    let f = Fixture::new();
    let mut req = make();
    req["user"] = build();
    req["merge"] = f.merge();
    let primary = dir(&f.ok(&["make"], req));
    let parents = f
        .git
        .run(&primary.join("src"), ["show", "-s", "--format=%P", "HEAD"])
        .unwrap();
    assert_eq!(parents.trim(), format!("{} {}", f.base, f.head));
    f.free(KEY, build());
    for purpose in ["test", "debug"] {
        let replay = json!({"purpose":purpose,"task":task(),"user":turn(purpose),
            "merge":f.merge(),"from_build":ID});
        f.ok(&["copy"], replay);
        f.free(&format!("{KEY}={purpose}"), turn(purpose));
    }
    f.delete_topic();
    assert_eq!(f.ok(&["remove", KEY], Value::Null)["salvage"], Value::Null);
    assert!(!primary.parent().unwrap().exists());
}

#[test]
fn unchanged_build_keeps_the_previous_proof_offline() {
    let f = Fixture::new();
    f.topic();
    f.free(KEY, turn("impl"));
    f.ok(&["make"], json!({"task":task(),"at":f.head,"user":build()}));
    f.disconnect();
    assert_eq!(f.free(KEY, build()), true);
    assert_eq!(f.ok(&["remove", KEY], Value::Null)["marked"], true);
}

#[test]
fn private_commit_blocks_removal_before_and_after_branch_deletion() {
    let f = Fixture::new();
    let worker = f.topic();
    let private = commit(&f.git, &worker.join("src"), "draft", "keep", "private");
    f.free(KEY, turn("impl"));
    f.err(&["remove", KEY], Value::Null, "not-on-forge");
    f.delete_topic();
    f.err(&["remove", KEY], Value::Null, "not-on-forge");
    assert_eq!(f.head(&worker), private);
}

#[test]
fn edit_after_free_blocks_removal_even_at_the_kept_head() {
    let f = Fixture::new();
    let worker = f.topic();
    f.free(KEY, turn("impl"));
    f.delete_topic();
    let draft = worker.join("src/draft");
    fs::write(&draft, "keep").unwrap();
    f.err(&["remove", KEY], Value::Null, "not-on-forge");
    assert_eq!(fs::read_to_string(draft).unwrap(), "keep");
}

#[test]
fn offline_free_releases_the_user_without_proving_a_head() {
    let f = Fixture::new();
    let worker = f.topic();
    f.disconnect();
    assert_eq!(f.free(KEY, turn("impl")), true);
    assert_eq!(f.free(KEY, turn("impl")), false);
    f.err(&["remove", KEY], Value::Null, "not-clean");
    fs::rename(f.root.join("offline"), f.root.join("demo.git")).unwrap();
    f.delete_topic();
    f.err(&["remove", KEY], Value::Null, "not-on-forge");
    assert_eq!(f.head(&worker), f.head);
}

#[test]
fn offline_free_at_a_different_commit_forgets_the_old_proof() {
    let f = Fixture::new();
    let test = dir(&f.ok(&["copy"], copy("test", &f.head)));
    let key = format!("{KEY}=test");
    f.free(&key, turn("test"));
    f.ok(&["copy"], copy("test", &f.base));
    f.delete_topic();
    f.disconnect();
    assert_eq!(f.free(&key, turn("test")), true);
    f.git
        .run(&test.join("src"), ["checkout", "--detach", &f.head])
        .unwrap();
    fs::rename(f.root.join("offline"), f.root.join("demo.git")).unwrap();
    f.err(&["remove", KEY], Value::Null, "not-on-forge");
}

#[test]
fn dirty_free_invalidates_the_previous_proof() {
    let f = Fixture::new();
    let worker = f.topic();
    f.free(KEY, turn("impl"));
    f.topic();
    let draft = worker.join("src/draft");
    fs::write(&draft, "draft").unwrap();
    f.free(KEY, turn("impl"));
    fs::remove_file(draft).unwrap();
    f.delete_topic();
    f.err(&["remove", KEY], Value::Null, "not-on-forge");
}

#[test]
fn detached_free_invalidates_proof_when_the_local_branch_advanced_privately() {
    let f = Fixture::new();
    let worker = f.topic();
    let proof = worker.join("pushed-head.json");
    f.free(KEY, turn("impl"));
    assert!(proof.is_file());
    f.topic();
    let src = worker.join("src");
    commit(&f.git, &src, "draft", "keep", "private");
    f.git.run(&src, ["checkout", "--detach", &f.head]).unwrap();
    f.free(KEY, turn("impl"));
    assert!(!proof.exists());
    f.delete_topic();
    f.err(&["remove", KEY], Value::Null, "not-on-forge");
}

#[test]
fn kept_detached_head_does_not_cover_a_private_local_branch() {
    let f = Fixture::new();
    let worker = f.topic();
    f.free(KEY, turn("impl"));
    let src = worker.join("src");
    commit(&f.git, &src, "draft", "keep", "private");
    f.git.run(&src, ["checkout", "--detach", &f.head]).unwrap();
    f.delete_topic();
    f.err(&["remove", KEY], Value::Null, "not-on-forge");
}

#[test]
fn salvage_bundles_a_kept_head_after_branch_deletion() {
    let f = Fixture::new();
    f.topic();
    f.free(KEY, turn("impl"));
    f.delete_topic();
    let removed = f.ok(&["remove", KEY, "--salvage"], Value::Null);
    let bundle = Path::new(removed["salvage"].as_str().unwrap()).with_extension("bundle");
    let heads = f
        .git
        .run(&f.seed, ["bundle", "list-heads", bundle.to_str().unwrap()])
        .unwrap();
    assert!(heads.contains(&f.head));
}

#[test]
fn salvage_skips_clean_replays_and_disposable_gate_changes() {
    let f = Fixture::new();
    let replay = json!({"purpose":"debug","task":task(),"user":turn("debug"),"merge":f.merge(),"from_build":ID});
    f.ok(&["copy"], replay);
    f.free(&format!("{KEY}=debug"), turn("debug"));
    let gate = dir(&f.ok(&["copy"], f.gate()));
    fs::write(gate.join("src/leftover"), "failed gate").unwrap();
    f.err(&["remove", KEY, "--salvage"], Value::Null, "in-use");
    f.free(&format!("{KEY}=gate"), build());
    let removed = f.ok(&["remove", KEY, "--salvage"], Value::Null);
    assert_eq!(removed.get("salvage"), Some(&Value::Null));
    assert!(!gate.parent().unwrap().exists());
    assert!(!f.root.join("work/salvage").exists());
    f.err(&["remove", KEY, "--salvage"], Value::Null, "gone");
}

#[test]
fn ordinary_removal_names_all_work_and_salvage_preserves_it_together() {
    let f = Fixture::new();
    let worker = dir(&f.ok(&["make"], make()));
    let test = dir(&f.ok(&["copy"], copy("test", &f.head)));
    let debug = dir(&f.ok(&["copy"], copy("debug", &f.base)));
    let test_key = format!("{KEY}=test");
    let debug_key = format!("{KEY}=debug");
    fs::write(worker.join("src/notes"), "worker draft").unwrap();
    let probe = commit(&f.git, &test.join("src"), "probe", "mine", "test probe");
    let private = commit(&f.git, &debug.join("src"), "changes", "local", "debug work");
    fs::write(debug.join("src/changes"), "debug draft").unwrap();
    f.free(KEY, turn("impl"));
    f.free(&test_key, turn("test"));
    f.free(&debug_key, turn("debug"));
    let (code, error) = f.call(&["remove", KEY], Value::Null);
    assert_eq!(code, 1);
    assert_eq!(error["code"], "not-on-forge");
    let why = error["error"].as_str().unwrap();
    for (key, work) in [
        (KEY, "edit"),
        (&test_key, "commit"),
        (&debug_key, "commit and edit"),
    ] {
        assert!(why.contains(&format!("{key} ({work})")), "{why}");
    }
    assert_eq!(f.head(&test), probe);
    assert_eq!(f.head(&debug), private);
    assert!(worker.join("src/notes").exists());
    assert!(!f.root.join("work/salvage").exists());
    assert!(!f.root.join("work/.tasks/.removed-demo-12").exists());
    // Failure to write salvage must leave all trees available to retry.
    let blocked = f.root.join("work/salvage");
    fs::write(&blocked, "blocked").unwrap();
    assert_ne!(f.call(&["remove", KEY, "--salvage"], Value::Null).0, 0);
    assert_eq!(f.head(&test), probe);
    assert_eq!(f.head(&debug), private);
    assert!(worker.join("src/notes").exists());
    assert!(!f.root.join("work/.tasks/.removed-demo-12").exists());
    fs::remove_file(blocked).unwrap();
    let removed = f.ok(&["remove", KEY, "--salvage"], Value::Null);
    assert!(!worker.parent().unwrap().exists());
    let index = fs::read(removed["salvage"].as_str().unwrap()).unwrap();
    let patches: Value = serde_json::from_slice(&index).unwrap();
    assert_eq!(patches.as_object().unwrap().len(), 3);
    for (key, text) in [(KEY, "worker draft"), (&debug_key, "debug draft")] {
        let patch = fs::read_to_string(patches[key].as_str().unwrap()).unwrap();
        assert!(patch.contains(text));
    }
    for (key, oid) in [(&test_key, probe), (&debug_key, private)] {
        let bundle = Path::new(patches[key].as_str().unwrap()).with_extension("bundle");
        let heads = f
            .git
            .run(&f.seed, ["bundle", "list-heads", bundle.to_str().unwrap()])
            .unwrap();
        assert!(heads.contains(&oid));
    }
    f.err(&["make"], make(), "removed");
}

#[test]
fn salvage_keeps_distinct_index_and_worktree_edits() {
    let f = Fixture::new();
    let src = dir(&f.ok(&["make"], make())).join("src");
    fs::write(src.join("base"), "staged only").unwrap();
    f.git.run(&src, ["add", "base"]).unwrap();
    fs::write(src.join("base"), "unstaged instead").unwrap();
    f.free(KEY, turn("impl"));
    let saved = f.ok(&["remove", KEY, "--salvage"], Value::Null);
    let patch = fs::read_to_string(saved["salvage"].as_str().unwrap()).unwrap();
    assert!(patch.contains("unstaged instead"));
    let index = patch
        .lines()
        .find_map(|l| l.strip_prefix("# staged patch: "))
        .unwrap();
    assert!(fs::read_to_string(index).unwrap().contains("staged only"));
}

#[test]
fn plain_retry_finishes_stopped_salvage_without_returning_its_path() {
    let f = Fixture::new();
    let worker = dir(&f.ok(&["make"], make()));
    fs::write(worker.join("src/draft"), "save this edit").unwrap();
    f.free(KEY, turn("impl"));

    // Stop branch deletion after the patch, rename and mark are in place.
    let reference = f.root.join("work/clones/demo/refs/heads/q12-fix");
    let blocked = reference.with_extension("lock");
    fs::write(&blocked, "held").unwrap();
    f.err(&["remove", KEY, "--salvage"], Value::Null, "tree");
    assert!(reference.exists() && !worker.parent().unwrap().exists());
    let retired = f.root.join("work/.tasks/.retired-demo-12");
    assert!(retired.is_dir());
    let mark = f.root.join("work/.tasks/.removed-demo-12");
    let journal: Value = serde_json::from_slice(&fs::read(&mark).unwrap()).unwrap();
    let patch = journal["result"]["salvage"].as_str().unwrap();

    fs::remove_file(blocked).unwrap();
    let (code, result) = f.call(&["remove", KEY], Value::Null);
    assert_eq!(code, 1);
    assert_eq!(result["code"], "gone");
    assert!(result["salvage"].is_null());
    assert!(!result.to_string().contains(patch));
    assert!(!reference.exists() && !retired.exists());
    assert!(
        fs::read_to_string(patch)
            .unwrap()
            .contains("save this edit")
    );
    f.err(&["make"], make(), "removed");
}

#[test]
fn removal_after_rename_keeps_the_mark_and_retries_cleanup() {
    let f = Fixture::new();
    let made = f.ok(&["make"], make());
    f.free(KEY, turn("impl"));
    let reference = f.root.join("work/clones/demo/refs/heads/q12-fix");
    let blocked = reference.with_extension("lock");
    fs::write(&blocked, "held").unwrap();
    f.err(&["remove", KEY], Value::Null, "tree");
    assert!(!dir(&made).exists());
    assert!(reference.exists());
    f.err(&["copy"], f.gate(), "removed");
    f.err(&["make"], make(), "removed");
    fs::remove_file(blocked).unwrap();
    f.ok(&["remove", KEY], Value::Null);
    assert!(!reference.exists());
    f.err(&["remove", KEY], Value::Null, "gone");
    f.err(&["make"], make(), "removed");
}

#[test]
fn unpushed_or_hidden_work_cannot_be_discarded() {
    let f = Fixture::new();
    let path = dir(&f.ok(&["make"], make()));
    let src = path.join("src");
    let private = commit(&f.git, &src, "work", "draft", "private");
    f.free(KEY, turn("impl"));
    let mut ask = make();
    ask["user"] = build();
    f.err(&["make"], ask, "not-clean");
    f.err(&["copy"], copy("debug", &private), "not-clean");
    f.git
        .run(
            &src,
            ["update-ref", "refs/remotes/origin/deleted", &private],
        )
        .unwrap();
    f.err(&["remove", KEY], Value::Null, "not-on-forge");
    fs::write(src.join(".gitignore"), "ignored\n").unwrap();
    fs::write(src.join("ignored"), "keep me").unwrap();
    f.err(&["remove", KEY], Value::Null, "not-on-forge");
    assert_eq!(fs::read_to_string(src.join("ignored")).unwrap(), "keep me");
    assert_eq!(f.head(&path), private);
    fs::remove_file(src.join("ignored")).unwrap();
    let removed = f.ok(&["remove", KEY, "--salvage"], Value::Null);
    let patch = Path::new(removed["salvage"].as_str().unwrap());
    let bundle = patch.with_extension("bundle");
    let heads = f
        .git
        .run(&f.seed, ["bundle", "list-heads", bundle.to_str().unwrap()])
        .unwrap();
    assert!(heads.contains(&private));
    assert!(fs::read_to_string(patch).unwrap().contains(".gitignore"));
    assert!(!path.exists());
}

// Roles' clean-report tests reduced to the local tree boundary.
#[test]
fn a_held_turn_lock_keeps_the_tree_unjudged() {
    let f = Fixture::new();
    let made = f.ok(&["make"], make());
    let dir = dir(&made);
    fs::remove_file(dir.join("task.json")).unwrap();
    f.err(&["remove", KEY], Value::Null, "in-use");
    f.free(KEY, turn("impl"));
    assert!(dir.join("src/README").is_file());
}

#[test]
fn a_new_review_keeps_a_tree_whose_record_cannot_be_read() {
    let f = Fixture::new();
    let req = json!({"task":task(),"user":turn("review"),"at":f.head});
    let dir = dir(&f.ok(&["make"], req.clone()));
    f.free(KEY, turn("review"));
    fs::remove_file(dir.join("task.json")).unwrap();
    fs::create_dir(dir.join("task.json")).unwrap();
    fs::write(dir.join("handoff.md"), "keep").unwrap();
    f.err(&["make"], req, "tree");
    assert!(dir.join("handoff.md").exists());
    assert!(dir.join("task.json").is_dir() && dir.join("src").is_dir());
}

#[test]
fn legacy_listing_and_removal_are_local() {
    let f = Fixture::new();
    let root = f.root.join("work");
    let legacy = root.join("worker/demo-12");
    fs::create_dir_all(&legacy).unwrap();
    fs::write(legacy.join("task.json"),json!({"seat":"worker","repo":"demo","issue":12,"branch":"topic","base":"origin/main","created_at":"20261218T171000Z","start":f.head}).to_string()).unwrap();
    let listed = f.ok(&["list"], Value::Null);
    assert_eq!(listed[0]["seat"], "worker");
    assert_eq!(listed[0]["key"], "host-a.worker.demo-12");
    let removed = f.ok(&["remove", "worker", "demo", "12"], Value::Null);
    assert_eq!(removed["key"], listed[0]["key"]);
    assert_eq!(removed["deregistered"], false);
    assert!(!legacy.exists());
}

#[test]
fn interrupted_copy_reseeds_output_and_recovers_an_unrecorded_checkout() {
    let f = Fixture::new();
    let main = dir(&f.ok(&["make"], make()));
    let copy_dir = main.parent().unwrap().join("demo-12-test");
    fs::write(main.join("build/warm"), "complete").unwrap();
    fs::create_dir_all(copy_dir.join("tmp")).unwrap();
    fs::create_dir(copy_dir.join("build")).unwrap();
    fs::write(copy_dir.join("build/warm"), "partial").unwrap();
    let made = f.ok(&["copy"], copy("test", &f.head));
    assert_eq!(made["reused"], false);
    assert_eq!(
        fs::read_to_string(copy_dir.join("build/warm")).unwrap(),
        "complete"
    );
    f.free(&format!("{KEY}=test"), turn("test"));
    fs::remove_file(copy_dir.join("task.json")).unwrap();
    fs::write(copy_dir.join("tmp/.tmp-stopped"), "{").unwrap();
    let retry = f.ok(&["copy"], copy("test", &f.base));
    assert_eq!(retry["reused"], false);
    assert_eq!(f.head(&copy_dir), f.base);
    assert_eq!(f.head(&main), f.base);
}

#[test]
fn interrupted_review_build_and_run_recover_before_reuse() {
    let f = Fixture::new();
    let path = f.root.join("work/.tasks/demo-12/demo-12");
    fs::create_dir_all(path.join("tmp")).unwrap();
    let review = json!({"task":task(),"user":turn("review"),"at":f.head});
    let mut request = make();
    for user in [turn("review"), build(), json!({"kind":"run","run":ID})] {
        request["user"] = user.clone();
        let req = if user == turn("review") {
            review.clone()
        } else {
            request.clone()
        };
        let made = f.ok(&["make"], req);
        assert_eq!(made["reused"], false);
        assert_eq!(dir(&made), path);
        f.free(KEY, user);
        fs::remove_file(path.join("task.json")).unwrap();
    }
    fs::write(path.join("src/draft"), "keep").unwrap();
    f.err(&["make"], review, "not-clean");
    assert_eq!(fs::read_to_string(path.join("src/draft")).unwrap(), "keep");
}

#[test]
fn partial_trees_list_and_retire_without_hiding_or_discarding_work() {
    let f = Fixture::new();
    let worker = dir(&f.ok(&["make"], make()));
    f.free(KEY, turn("impl"));
    let debug = dir(&f.ok(&["copy"], copy("debug", &f.head)));
    f.free(&format!("{KEY}=debug"), turn("debug"));
    fs::remove_file(debug.join("task.json")).unwrap();
    let pending = worker.parent().unwrap().join("demo-12-test");
    fs::create_dir_all(pending.join("tmp")).unwrap();
    let main = f.root.join("work/.main/demo");
    fs::create_dir_all(main.join("build")).unwrap();
    let rows = f.ok(&["list"], Value::Null);
    for key in [
        KEY,
        "host-a=demo",
        "host-a=demo=12=debug",
        "host-a=demo=12=test",
    ] {
        assert!(
            rows.as_array().unwrap().iter().any(|r| r["key"] == key),
            "{rows}"
        );
    }
    f.ok(&["remove", "host-a=demo"], Value::Null);
    assert!(!main.exists());
    fs::write(debug.join("src/draft"), "keep me").unwrap();
    f.err(&["remove", KEY], Value::Null, "not-on-forge");
    assert!(pending.exists() && worker.exists());
    let saved = f.ok(&["remove", KEY, "--salvage"], Value::Null);
    assert!(
        fs::read_to_string(saved["salvage"].as_str().unwrap())
            .unwrap()
            .contains("keep me")
    );
    assert!(!worker.parent().unwrap().exists());
}

#[test]
fn plain_remove_of_an_unrecorded_clean_tree_still_marks_the_place() {
    let f = Fixture::new();
    let debug = dir(&f.ok(&["copy"], copy("debug", &f.head)));
    f.free(&format!("{KEY}=debug"), turn("debug"));
    fs::remove_file(debug.join("task.json")).unwrap();
    let foreign = debug.join("handoff.md");
    fs::write(&foreign, "keep").unwrap();
    assert_ne!(f.call(&["remove", KEY], Value::Null).0, 0);
    assert!(foreign.is_file());
    fs::remove_file(foreign).unwrap();
    assert_eq!(f.ok(&["remove", KEY], Value::Null)["marked"], true);
    f.err(&["make"], make(), "removed");
}

#[test]
fn interrupted_main_removal_keeps_the_journal_outside_the_partial_tree() {
    let f = Fixture::new();
    let main = f.root.join("work/.main/demo");
    let retired = main.with_file_name(".retired-demo");
    let marker = main.with_file_name(".removed-demo");
    fs::create_dir_all(main.join("tmp")).unwrap();
    // An invalid clone stops prune, preserving the directory as renamed.
    let clone = f.root.join("work/clones/demo");
    fs::create_dir_all(&clone).unwrap();
    f.git.run(&clone, ["init", "--bare"]).unwrap();
    let config = fs::read(clone.join("config")).unwrap();
    fs::write(clone.join("config"), "[invalid").unwrap();
    f.err(&["remove", "host-a=demo"], Value::Null, "tree");
    assert!(marker.is_file());
    // Restore the exact contents from just before the rename.
    fs::rename(&retired, &main).unwrap();
    fs::write(clone.join("config"), config).unwrap();
    let result = f.ok(&["remove", "host-a=demo", "--salvage"], Value::Null);
    assert_eq!(result["marked"], false);
    assert!(!main.exists() && !retired.exists() && !marker.exists());
}

#[test]
fn interrupted_main_removal_finishes_on_make_after_rename() {
    let f = Fixture::new();
    let ask = json!({"kind":"main","repo":"demo","user":build()});
    let main = dir(&f.ok(&["make"], ask.clone()));
    f.free("host-a=demo", build());
    let retired = main.with_file_name(".retired-demo");
    let marker = main.with_file_name(".removed-demo");
    let journal = json!({"result":{"key":"host-a=demo","marked":false,"salvage":null},"disposal":"delete","saved":[],"files":[],"life":0,"unknown":false});
    fs::write(&marker, journal.to_string()).unwrap();
    fs::rename(&main, &retired).unwrap();
    let made = f.ok(&["make"], ask);
    assert_eq!(made["reused"], false);
    assert_eq!(f.head(&main), f.base);
    assert!(!retired.exists() && !marker.exists());
}

#[test]
fn interrupted_salvage_leaves_scratch_that_partial_removal_accepts() {
    let f = Fixture::new();
    let test = dir(&f.ok(&["copy"], copy("test", &f.head)));
    f.free(&format!("{KEY}=test"), turn("test"));
    fs::remove_file(test.join("task.json")).unwrap();
    fs::remove_dir(test.join("tmp")).unwrap();
    fs::write(test.join("src/draft"), "save the draft").unwrap();
    // Stop removal where the patch is written. Record where Git saw the private
    // index so we can restore the scratch left by a stop during the salvage.
    let blocked = f.root.join("work/salvage");
    fs::write(&blocked, "blocked").unwrap();
    let trace = f.root.join("trace");
    fs::write(
        f.root.join("gitconfig"),
        format!(
            "[trace2]\neventTarget = \"{}\"\nenvVars = GIT_INDEX_FILE\n",
            trace.display()
        ),
    )
    .unwrap();
    f.err(&["remove", KEY, "--salvage"], Value::Null, "tree");
    let index = fs::read_to_string(trace)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|e| {
            e["param"] == "GIT_INDEX_FILE"
                && e["value"]
                    .as_str()
                    .is_some_and(|s| s.ends_with("salvage.index"))
        })
        .unwrap();
    let index = Path::new(index["value"].as_str().unwrap());
    assert!(index.starts_with(&test));
    fs::create_dir(index.parent().unwrap()).unwrap();
    fs::write(index, "partial").unwrap();
    fs::remove_file(blocked).unwrap();
    f.err(&["remove", KEY], Value::Null, "not-on-forge");
    let result = f.ok(&["remove", KEY, "--salvage"], Value::Null);
    assert!(
        fs::read_to_string(result["salvage"].as_str().unwrap())
            .unwrap()
            .contains("save the draft")
    );
    assert!(!test.exists());
}

#[test]
fn interrupted_gate_merge_retries_only_in_a_registered_checkout() {
    let f = Fixture::new();
    f.git.run(&f.seed, ["checkout", "topic"]).unwrap();
    let other = commit(&f.git, &f.seed, "base", "conflict", "conflict");
    f.git.run(&f.seed, ["push", "origin", "topic"]).unwrap();
    let gate = dir(&f.ok(&["copy"], f.gate()));
    f.free(&format!("{KEY}=gate"), build());
    fs::remove_file(gate.join("task.json")).unwrap();
    let src = gate.join("src");
    f.git.run(&src, ["reset", "--hard", &f.base]).unwrap();
    let merge = f
        .git
        .output(
            &src,
            [
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "merge",
                "--no-commit",
                &other,
            ],
        )
        .unwrap();
    assert!(!merge.ok);
    assert!(
        !f.git
            .run(&src, ["ls-files", "--unmerged"])
            .unwrap()
            .is_empty()
    );
    let link = src.join(".git");
    let saved = gate.join("tmp/link");
    fs::rename(&link, &saved).unwrap();
    assert_ne!(f.call(&["copy"], f.gate()).0, 0);
    fs::rename(&saved, &link).unwrap();
    let made = f.ok(&["copy"], f.gate());
    assert_eq!(made["reused"], false);
    assert_eq!(fs::read_to_string(src.join("base")).unwrap(), "there");
    assert!(src.join("topic").exists());
}

#[test]
fn main_can_be_recreated_after_a_stop_before_marker_cleanup() {
    let f = Fixture::new();
    let main = json!({"kind":"main","repo":"demo","user":build()});
    let key = "host-a=demo";
    let marker = f.root.join("work/.main/.removed-demo");
    fs::create_dir_all(marker.parent().unwrap()).unwrap();
    let stale = json!({"result":{"key":key,"freed_bytes":0}}).to_string();
    fs::write(&marker, &stale).unwrap();
    let made = f.ok(&["make"], main.clone());
    assert!(!marker.exists());
    assert_eq!(f.head(&dir(&made)), f.base);
    f.free(key, build());
    assert!(
        f.ok(&["remove", key], Value::Null)["freed_bytes"]
            .as_u64()
            .unwrap()
            > 0
    );
    fs::write(&marker, stale).unwrap();
    f.err(&["remove", key], Value::Null, "gone");
    assert!(!marker.exists());
    f.ok(&["make"], main);
}

#[test]
fn refused_build_and_run_cannot_refresh_a_dirty_worker() {
    let f = Fixture::new();
    let path = dir(&f.ok(&["make"], make()));
    f.free(KEY, turn("impl"));
    let src = path.join("src");
    let record = fs::read(path.join("task.json")).unwrap();
    fs::write(src.join("draft"), "keep").unwrap();
    f.git.run(&f.seed, ["checkout", "-b", "advance"]).unwrap();
    let pushed = commit(&f.git, &f.seed, "advance", "later", "later");
    f.git.run(&f.seed, ["push", "origin", "advance"]).unwrap();
    for user in [build(), json!({"kind":"run","run":ID})] {
        let req = json!({"task":task(),"user":user,"create":{"kind":"pull-request",
            "branch":"advance","verdict_heads":[pushed]}});
        f.err(&["make"], req, "not-clean");
        assert_eq!(f.head(&path), f.base);
        assert_eq!(
            f.git
                .run(&src, ["rev-parse", "refs/heads/q12-fix"])
                .unwrap()
                .trim(),
            f.base
        );
        assert!(!f.git.output(&src, ["rev-parse", "@{u}"]).unwrap().ok);
        assert_eq!(fs::read(path.join("task.json")).unwrap(), record);
        assert_eq!(fs::read_to_string(src.join("draft")).unwrap(), "keep");
    }
}

#[test]
fn validation_is_independent_of_checkout_path() {
    let f = Fixture::new();
    let merge = json!({"task":task(),"user":build(),"merge":f.merge(),"create":{
        "kind":"pull-request","branch":"topic","verdict_heads":[f.head]}});
    for (field, bad) in [
        ("branch", json!("")),
        ("base", json!("")),
        ("verdict_heads", json!(["short"])),
        ("delivery", json!({"seq":-1})),
        ("delivery", json!({"seq":3,"stream_created":null})),
    ] {
        let mut req = merge.clone();
        req["create"][field] = bad;
        f.err(&["make"], req, "bad-request");
    }
    for user in [build(), json!({"kind":"run","run":ID})] {
        let mut req = make();
        req["user"] = user;
        req["create"]["delivery"] = json!({"stream_created":10});
        f.err(&["make"], req, "bad-request");
    }
    for (cmd, mut req) in [("make", make()), ("copy", copy("debug", &f.head))] {
        req["seat"] = "bad seat".into();
        f.err(&[cmd], req, "bad-request");
    }
    let mut req = make();
    req["repo"] = "../bad".into();
    f.err(&["make"], req, "bad-request");
    assert_eq!(f.ok(&["list"], Value::Null), json!([]));
}

#[test]
fn unrecorded_merge_is_reproducible_but_a_private_commit_is_kept() {
    let f = Fixture::new();
    let ask = json!({"task":task(),"user":build(),"create":make()["create"],"merge":f.merge()});
    let primary = dir(&f.ok(&["make"], ask.clone()));
    f.free(KEY, build());
    fs::remove_file(primary.join("task.json")).unwrap();
    assert_eq!(f.ok(&["make"], ask.clone())["reused"], false);
    f.free(KEY, build());
    assert!(primary.join("src/base").exists() && primary.join("src/topic").exists());

    let gate = dir(&f.ok(&["copy"], f.gate()));
    let key = format!("{KEY}=gate");
    f.free(&key, build());
    fs::remove_file(gate.join("task.json")).unwrap();
    assert_eq!(f.ok(&["copy"], f.gate())["reused"], false);
    f.free(&key, build());

    fs::remove_file(primary.join("task.json")).unwrap();
    let mine = commit(
        &f.git,
        &primary.join("src"),
        "private",
        "keep",
        "private work",
    );
    f.err(&["make"], ask, "not-clean");
    f.err(&["remove", KEY], Value::Null, "not-on-forge");
    assert_eq!(f.head(&primary), mine);
    let saved = f.ok(&["remove", KEY, "--salvage"], Value::Null);
    let bundle = Path::new(saved["salvage"].as_str().unwrap()).with_extension("bundle");
    let heads = f
        .git
        .run(&f.seed, ["bundle", "list-heads", bundle.to_str().unwrap()])
        .unwrap();
    assert!(heads.contains(&mine));
}

/// hgl-ai#4867: a commit on `main` that the forge keeps under a ref which is no branch, as
/// the lander's staged merges. The task's clone has never seen it.
fn staged(f: &Fixture) -> String {
    f.git
        .run(
            &f.root.join("demo.git"),
            ["config", "uploadpack.allowAnySHA1InWant", "true"],
        )
        .unwrap();
    f.git
        .run(&f.seed, ["checkout", "--detach", "main"])
        .unwrap();
    let base = commit(&f.git, &f.seed, "ahead", "ahead", "ahead");
    f.git
        .run(
            &f.seed,
            ["push", "origin", &format!("HEAD:{}", kept(&base))],
        )
        .unwrap();
    base
}
fn kept(base: &str) -> String {
    format!("refs/landing/ahead/{base}")
}
fn drop_staged(f: &Fixture, base: &str) {
    f.git
        .run(&f.seed, ["push", "origin", "--delete", &kept(base)])
        .unwrap();
}
/// The gate's merge onto `base`: in the task's tree, or in the copy.
fn onto(f: &Fixture, word: &str, base: &str) -> Value {
    let mut ask = if word == "copy" { f.gate() } else { make() };
    ask["user"] = build();
    ask["merge"] = json!({"head":f.head,"base":base});
    ask
}

#[test]
fn a_gate_merges_onto_a_base_that_only_a_landing_ref_holds() {
    for (word, key) in [("make", KEY.to_owned()), ("copy", format!("{KEY}=gate"))] {
        let f = Fixture::new();
        let base = staged(&f);
        let tree = dir(&f.ok(&[word], onto(&f, word, &base)));
        let src = tree.join("src");
        assert!(src.join("ahead").exists() && src.join("topic").exists());
        let parents = f
            .git
            .run(&src, ["show", "-s", "--format=%P", "HEAD"])
            .unwrap();
        assert_eq!(parents.trim(), format!("{base} {}", f.head), "{word}");
        drop_staged(&f, &base);
        assert_eq!(f.free(&key, build()), true);
        // The next gate, on `main`.
        let moved = f.ok(&[word], onto(&f, word, &f.base));
        assert_eq!(moved["reused"], true, "{word}");
        assert!(!src.join("ahead").exists(), "{word}");
        f.free(&key, build());
        assert_eq!(f.ok(&["remove", KEY], Value::Null)["salvage"], Value::Null);
        assert!(!tree.exists(), "{word}");
    }
}

/// Without the kept proof the merge itself is judged again.
#[test]
fn a_merge_onto_a_served_base_is_no_unpushed_work() {
    let f = Fixture::new();
    let base = staged(&f);
    let tree = dir(&f.ok(&["make"], onto(&f, "make", &base)));
    drop_staged(&f, &base);
    let proof = tree.join("pushed-head.json");
    fs::remove_file(&proof).unwrap();
    f.free(KEY, build());
    assert!(proof.exists());
    fs::remove_file(&proof).unwrap();
    f.ok(&["make"], onto(&f, "make", &f.base));
    f.free(KEY, build());

    // A commit on top of such a merge is still the user's.
    f.ok(&["make"], onto(&f, "make", &base));
    let mine = commit(&f.git, &tree.join("src"), "private", "keep", "private");
    f.free(KEY, build());
    f.err(&["make"], onto(&f, "make", &f.base), "not-clean");
    f.err(&["remove", KEY], Value::Null, "not-on-forge");
    assert_eq!(f.head(&tree), mine);
}

/// The change is in the staged base already, so the tree stands at the base itself.
#[test]
fn a_served_base_that_has_the_head_can_go() {
    let mut f = Fixture::new();
    f.head = f.git.run(&f.seed, ["rev-parse", "main~1"]).unwrap();
    f.head.truncate(40);
    let base = staged(&f);
    let tree = dir(&f.ok(&["make"], onto(&f, "make", &base)));
    assert_eq!(f.head(&tree), base);
    drop_staged(&f, &base);
    fs::remove_file(tree.join("pushed-head.json")).unwrap();
    f.free(KEY, build());
    f.ok(&["remove", KEY], Value::Null);
    assert!(!tree.exists());
}

#[test]
fn an_unrecorded_checkout_on_a_served_base_recovers() {
    // Stopped after the merge, or before it.
    for merged in [true, false] {
        for ref_gone in [false, true] {
            for next in ["make", "remove"] {
                let case = format!("merged {merged}, ref gone {ref_gone}, {next}");
                let f = Fixture::new();
                let base = staged(&f);
                let tree = dir(&f.ok(&["make"], onto(&f, "make", &base)));
                f.free(KEY, build());
                for name in ["task.json", "pushed-head.json"] {
                    fs::remove_file(tree.join(name)).unwrap();
                }
                if !merged {
                    f.git
                        .run(&tree.join("src"), ["checkout", "--detach", &base])
                        .unwrap();
                }
                if ref_gone {
                    drop_staged(&f, &base);
                }
                if next == "make" {
                    let made = f.ok(&["make"], onto(&f, "make", &f.base));
                    assert_eq!(made["reused"], false, "{case}");
                } else {
                    f.ok(&["remove", KEY], Value::Null);
                    assert!(!tree.exists(), "{case}");
                }
            }
        }
    }
}

/// The forge lists its branches, and the question for one commit by its id gets no answer.
#[test]
fn a_failed_lookup_of_a_served_base_can_be_retried() {
    for state in ["recorded", "merged", "at the base"] {
        let f = Fixture::new();
        let base = staged(&f);
        let tree = dir(&f.ok(&["make"], onto(&f, "make", &base)));
        f.free(KEY, build());
        fs::remove_file(tree.join("pushed-head.json")).unwrap();
        if state != "recorded" {
            fs::remove_file(tree.join("task.json")).unwrap();
        }
        if state == "at the base" {
            f.git
                .run(&tree.join("src"), ["checkout", "--detach", &base])
                .unwrap();
        }
        // Only the empty repository in the tree's scratch is sent to a forge that is gone.
        let config = f.root.join("gitconfig");
        let before = fs::read_to_string(&config).unwrap();
        let lost = f.root.join("lost");
        let root = f.root.display();
        fs::write(
            &lost,
            format!("[url \"{root}/gone.git\"]\ninsteadOf = \"{root}/demo.git\"\n"),
        )
        .unwrap();
        fs::write(
            &config,
            format!(
                "{before}\n[includeIf \"gitdir:{}/tmp/\"]\npath = \"{}\"\n",
                tree.display(),
                lost.display()
            ),
        )
        .unwrap();
        f.err(&["remove", KEY], Value::Null, "not-clean");
        f.err(&["make"], onto(&f, "make", &f.base), "not-clean");
        assert!(tree.join("src/ahead").exists(), "{state}");
        fs::write(&config, before).unwrap();
        f.ok(&["remove", KEY], Value::Null);
        assert!(!tree.exists(), "{state}");
    }
}

/// Git words the refusal by its protocol and by what the server allows.
#[test]
fn a_refused_id_is_work_not_on_the_forge() {
    for (protocol, any) in [("0", "true"), ("0", "false"), ("2", "true")] {
        let f = Fixture::new();
        let tree = dir(&f.ok(&["make"], onto(&f, "make", &f.base)));
        commit(&f.git, &tree.join("src"), "private", "keep", "private");
        f.free(KEY, build());
        fs::remove_file(tree.join("task.json")).unwrap();
        f.git
            .run(
                &f.root.join("demo.git"),
                ["config", "uploadpack.allowAnySHA1InWant", any],
            )
            .unwrap();
        fs::write(
            f.root.join("gitconfig"),
            format!("[protocol]\nversion = {protocol}\n"),
        )
        .unwrap();
        f.err(&["remove", KEY], Value::Null, "not-on-forge");
        assert!(tree.join("src/private").exists(), "{protocol} {any}");
    }
}

#[test]
fn a_base_that_only_the_clone_has_is_refused() {
    let f = Fixture::new();
    staged(&f);
    let worker = f.topic();
    let src = worker.join("src");
    let private = commit(&f.git, &src, "private", "draft", "private");
    // The worker's tree is clean at its pushed head; the clone keeps the commit.
    f.git.run(&src, ["reset", "--hard", &f.head]).unwrap();
    f.free(KEY, turn("impl"));
    let clone = f.root.join("work/clones/demo");
    f.git
        .run(&clone, ["cat-file", "-e", &private])
        .expect("the clone has it");
    let unknown = "1".repeat(40);
    for base in [&private, &unknown] {
        f.err(&["copy"], onto(&f, "copy", base), "not-clean");
        assert!(!worker.with_file_name("demo-12-gate").exists());
        f.err(&["make"], onto(&f, "make", base), "not-clean");
    }
    assert_eq!(f.head(&worker), f.head);
}

/// An arbitrary served id is neither a staged gate head nor a replay base.
#[test]
fn a_served_commit_is_no_head_and_no_replay_base() {
    let f = Fixture::new();
    let base = staged(&f);
    let mut gate = f.gate();
    gate["merge"] = json!({"head":base,"base":f.base});
    f.ok(&["copy"], gate.clone());
    f.free(&format!("{KEY}=gate"), build());
    let replay = json!({"purpose":"test","task":task(),"user":turn("test"),
        "merge":{"head":f.head,"base":base},"from_build":ID});
    // Even the live, fetched train tip is not on main.
    f.err(&["copy"], replay.clone(), "not-clean");
    drop_staged(&f, &base);
    f.err(&["copy"], gate, "not-clean");
    f.err(&["copy"], replay, "not-clean");
}

/// `make`, of the life that began at `life`.
fn of(life: u64) -> Value {
    let mut ask = make();
    ask["life"] = life.into();
    ask
}

/// hgl-ai#4418: the issue is closed and opened again. A late request of the life that
/// ended stays refused, before the place is made again and after it.
#[test]
fn a_later_life_makes_the_place_again_on_its_branch() {
    let f = Fixture::new();
    let first = f.topic();
    f.free(KEY, turn("impl"));
    f.ok(&["remove", KEY], Value::Null);
    f.err(&["make"], make(), "removed");

    let made = f.ok(&["make"], of(70));
    assert_eq!(dir(&made), first);
    assert_eq!(made["reused"], false);
    // The request names no branch, and its title would give another.
    assert_eq!(made["file"]["branch"], "topic");
    assert_eq!(f.head(&first), f.head);
    f.err(&["make"], make(), "removed");
    f.err(&["make"], of(69), "removed");
    assert_eq!(f.ok(&["make"], of(70))["reused"], true);
    f.free(KEY, turn("impl"));
    // A build names no life, and takes the place as it stands.
    f.ok(&["copy"], f.gate());
    f.free(&format!("{KEY}=gate"), build());

    // This life ends too, and only a later one gets past its mark.
    f.ok(&["remove", KEY], Value::Null);
    for late in [make(), of(69), of(70)] {
        f.err(&["make"], late, "removed");
    }
    f.err(&["copy"], f.gate(), "removed");
    let mut test = copy("test", &f.head);
    test["life"] = 71.into();
    f.ok(&["copy"], test);
    let life = fs::read(first.with_file_name("life.json")).unwrap();
    let life: Value = serde_json::from_slice(&life).unwrap();
    assert_eq!(life["life"], 71);
    assert_eq!(life["branch"], "topic");
    assert_eq!(life["opened"].as_array().unwrap().len(), 2);
}

/// The place was made in a later life from the start, as on a host that is new to the
/// task: its mark still tells that life from the next.
#[test]
fn a_place_keeps_the_life_that_it_was_made_in() {
    let f = Fixture::new();
    f.ok(&["make"], of(70));
    f.err(&["make"], make(), "removed");
    f.free(KEY, turn("impl"));
    f.ok(&["remove", KEY], Value::Null);
    f.err(&["make"], of(70), "removed");
    f.ok(&["make"], of(71));
    // Another user has it: a later life does not take it over.
    let mut next = of(72);
    next["user"] = turn("debug");
    f.err(&["make"], next, "in-use");
    assert_eq!(f.ok(&["make"], of(71))["reused"], true);
}

#[test]
fn a_later_life_finishes_a_removal_that_was_cut_short() {
    let f = Fixture::new();
    f.ok(&["make"], make());
    f.free(KEY, turn("impl"));
    let reference = f.root.join("work/clones/demo/refs/heads/q12-fix");
    let blocked = reference.with_extension("lock");
    let retired = f.root.join("work/.tasks/.retired-demo-12");
    // The second round has the mark of the first beside it.
    for (life, late) in [(70, make()), (71, of(70))] {
        fs::write(&blocked, "held").unwrap();
        f.err(&["remove", KEY], Value::Null, "tree");
        assert!(retired.is_dir());
        f.err(&["make"], of(life), "tree");
        fs::remove_file(&blocked).unwrap();
        f.err(&["make"], late, "removed");
        assert_eq!(f.ok(&["make"], of(life))["reused"], false);
        assert!(!retired.exists());
        f.free(KEY, turn("impl"));
    }
}

const REOPEN: [&str; 4] = ["reopen", KEY, "--reason", "the issue was opened again"];

#[test]
fn a_removed_place_is_opened_again_by_hand_and_the_record_stays() {
    let f = Fixture::new();
    f.err(&REOPEN, Value::Null, "not-removed");
    let path = f.topic();
    f.err(&REOPEN, Value::Null, "not-removed");
    f.free(KEY, turn("impl"));
    f.ok(&["remove", KEY], Value::Null);
    f.err(
        &["reopen", KEY, "--reason", " "],
        Value::Null,
        "bad-request",
    );
    let test = format!("{KEY}=test");
    f.err(
        &["reopen", &test, "--reason", "x"],
        Value::Null,
        "bad-request",
    );
    f.err(&["make"], make(), "removed");

    let opened = f.ok(&REOPEN, Value::Null);
    assert_eq!(opened["branch"], "topic");
    assert_eq!(opened["life"], 0);
    f.err(&REOPEN, Value::Null, "not-removed");
    let made = f.ok(&["make"], make());
    assert_eq!(made["file"]["branch"], "topic");
    assert_eq!(f.head(&path), f.head);
    f.free(KEY, turn("impl"));

    f.ok(&["remove", KEY], Value::Null);
    f.err(&["make"], make(), "removed");
    let mark = fs::read(f.root.join("work/.tasks/.removed-demo-12")).unwrap();
    let mark: Value = serde_json::from_slice(&mark).unwrap();
    let record = &mark["opened"][0];
    assert_eq!(record["reason"], REOPEN[3]);
    assert_eq!(record["at"], opened["opened_at"]);
    assert_eq!(record["branch"], "topic");
    assert_eq!(record["after"]["result"]["branch"], "topic");
}

#[test]
fn reopen_with_branch_starts_reopened_copy_on_claimed_branch() {
    let f = Fixture::new();
    // Create the forge's claimed branch with a distinct commit from the stale branch.
    f.git
        .run(&f.seed, ["checkout", "-b", "v3/q12-task", "main"])
        .unwrap();
    let claimed_head = commit(&f.git, &f.seed, "claimed", "claimed work", "claimed");
    f.git
        .run(&f.seed, ["push", "origin", "v3/q12-task"])
        .unwrap();

    // Make and remove the copy on the stale branch `topic`.
    let path = f.topic();
    f.free(KEY, turn("impl"));
    let gone = f.ok(&["remove", KEY], Value::Null);
    assert_eq!(gone["branch"], "topic");

    // Reopen with `--branch v3/q12-task` records and returns the claimed branch.
    let opened = f.ok(
        &[
            "reopen",
            KEY,
            "--reason",
            "use forge claimed branch",
            "--branch",
            "v3/q12-task",
        ],
        Value::Null,
    );
    assert_eq!(opened["branch"], "v3/q12-task");
    assert_eq!(opened["life"], 0);

    // Next `make` (even without `create.branch`) starts directly on `v3/q12-task` at its tip.
    let made = f.ok(&["make"], make());
    assert_eq!(made["reused"], false);
    assert_eq!(made["file"]["branch"], "v3/q12-task");
    assert_eq!(f.head(&path), claimed_head);
    f.free(KEY, turn("impl"));

    // Next removal keeps the claimed branch and preserves the opening history + prior mark branch.
    let gone2 = f.ok(&["remove", KEY], Value::Null);
    assert_eq!(gone2["branch"], "v3/q12-task");
    let mark = fs::read(f.root.join("work/.tasks/.removed-demo-12")).unwrap();
    let mark: Value = serde_json::from_slice(&mark).unwrap();
    let record = &mark["opened"][0];
    assert_eq!(record["reason"], "use forge claimed branch");
    assert_eq!(record["branch"], "v3/q12-task");
    assert_eq!(record["after"]["result"]["branch"], "topic");
}

#[test]
fn a_place_is_not_opened_by_hand_while_its_mark_names_a_salvage() {
    let f = Fixture::new();
    let worker = dir(&f.ok(&["make"], make()));
    fs::write(worker.join("src/draft"), "save this edit").unwrap();
    f.free(KEY, turn("impl"));
    let saved = f.ok(&["remove", KEY, "--salvage"], Value::Null);
    let patch = Path::new(saved["salvage"].as_str().unwrap());
    let (code, refused) = f.call(&REOPEN, Value::Null);
    assert_eq!((code, &refused["code"]), (1, &json!("not-on-forge")));
    let why = refused["error"].as_str().unwrap();
    let name = patch.file_name().unwrap().to_str().unwrap();
    assert!(why.contains(&format!("salvage/{name}")), "{why}");
    f.err(&["make"], make(), "removed");
    fs::rename(patch, f.root.join("dealt-with.patch")).unwrap();
    f.ok(&REOPEN, Value::Null);
    f.ok(&["make"], make());
}

/// The proof that `free` kept lets a place go after its branch did. A new tree would
/// start without that commit.
#[test]
fn a_place_is_not_opened_by_hand_while_the_forge_lacks_its_branch() {
    let f = Fixture::new();
    f.topic();
    f.free(KEY, turn("impl"));
    f.delete_topic();
    f.ok(&["remove", KEY], Value::Null);
    let (code, refused) = f.call(&REOPEN, Value::Null);
    assert_eq!((code, &refused["code"]), (1, &json!("not-on-forge")));
    assert!(refused["error"].as_str().unwrap().contains(&f.head));
    f.git.run(&f.seed, ["push", "origin", "topic"]).unwrap();
    f.ok(&REOPEN, Value::Null);
    f.ok(&["make"], make());
}

/// #4531: a later life opened the place and ended clean. The salvage before it still counts,
/// and so does each patch that its index lists.
#[test]
fn a_place_is_not_opened_by_hand_while_an_earlier_salvage_is_left() {
    for named in [true, false] {
        let f = Fixture::new();
        let worker = dir(&f.ok(&["make"], make()));
        let debug = dir(&f.ok(&["copy"], copy("debug", &f.head)));
        for tree in [&worker, &debug] {
            fs::write(tree.join("src/draft"), "save this edit").unwrap();
        }
        f.free(KEY, turn("impl"));
        f.free(&format!("{KEY}=debug"), turn("debug"));
        let saved = f.ok(&["remove", KEY, "--salvage"], Value::Null);
        let index = PathBuf::from(saved["salvage"].as_str().unwrap());
        let patches: Value = serde_json::from_slice(&fs::read(&index).unwrap()).unwrap();
        let patches: Vec<_> = patches
            .as_object()
            .unwrap()
            .values()
            .map(|p| PathBuf::from(p.as_str().unwrap()))
            .collect();
        assert_eq!(patches.len(), 2);
        f.ok(&["make"], of(70));
        f.free(KEY, turn("impl"));
        assert_eq!(f.ok(&["remove", KEY], Value::Null)["salvage"], Value::Null);
        if !named {
            // The mark of a removal before this change names only the index.
            let path = f.root.join("work/.tasks/.removed-demo-12");
            let mut mark: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            let after = mark["opened"][0]["after"].as_object_mut().unwrap();
            after.remove("saved").unwrap();
            after.remove("files").unwrap();
            fs::write(path, mark.to_string()).unwrap();
        }

        let refused = |files: &[&PathBuf]| {
            let (code, refused) = f.call(&REOPEN, Value::Null);
            assert_eq!((code, &refused["code"]), (1, &json!("not-on-forge")));
            let why = refused["error"].as_str().unwrap();
            for file in files {
                let name = file.file_name().unwrap().to_str().unwrap();
                assert!(why.contains(&format!("salvage/{name}")), "{why}");
            }
        };
        refused(&[&index, &patches[0], &patches[1]]);
        fs::remove_file(&index).unwrap();
        refused(&[&patches[0], &patches[1]]);
        fs::remove_file(&patches[0]).unwrap();
        refused(&[&patches[1]]);
        fs::remove_file(&patches[1]).unwrap();
        f.ok(&REOPEN, Value::Null);
        f.ok(&["make"], of(70));
    }
}

/// Review of #4821: only the separate patch has an edit that was staged and then undone in
/// the file.
#[test]
fn a_place_is_not_opened_by_hand_while_a_file_beside_its_patch_is_left() {
    let f = Fixture::new();
    let src = dir(&f.ok(&["make"], make())).join("src");
    commit(&f.git, &src, "mine", "mine", "mine");
    fs::write(src.join("base"), "staged only").unwrap();
    f.git.run(&src, ["add", "base"]).unwrap();
    f.git
        .run(&src, ["restore", "--source=HEAD", "--worktree", "base"])
        .unwrap();
    f.free(KEY, turn("impl"));
    let saved = f.ok(&["remove", KEY, "--salvage"], Value::Null);
    let patch = PathBuf::from(saved["salvage"].as_str().unwrap());
    let text = fs::read_to_string(&patch).unwrap();
    let staged = text
        .lines()
        .find_map(|l| l.strip_prefix("# staged patch: "));
    let staged = PathBuf::from(staged.unwrap());
    assert!(fs::read_to_string(&staged).unwrap().contains("staged only"));
    let bundle = patch.with_extension("bundle");
    fs::remove_file(&patch).unwrap();
    for file in [&staged, &bundle] {
        let (code, refused) = f.call(&REOPEN, Value::Null);
        assert_eq!((code, &refused["code"]), (1, &json!("not-on-forge")));
        let why = refused["error"].as_str().unwrap();
        assert!(
            why.contains(file.file_name().unwrap().to_str().unwrap()),
            "{why}"
        );
        fs::remove_file(file).unwrap();
    }
    let (_, refused) = f.call(&REOPEN, Value::Null);
    let why = refused["error"].as_str().unwrap();
    assert!(why.contains("branch ended at"), "{why}");
}

/// Review of #4821: a rebase after an opening by hand can take the tip off the forge.
#[test]
fn an_opening_by_hand_does_not_settle_the_tip_before_it() {
    let f = Fixture::new();
    f.topic();
    f.free(KEY, turn("impl"));
    f.ok(&["remove", KEY], Value::Null);
    f.ok(&REOPEN, Value::Null);
    f.rebase_topic();
    f.ok(&["make"], make());
    f.free(KEY, turn("impl"));
    f.ok(&["remove", KEY], Value::Null);
    let (code, refused) = f.call(&REOPEN, Value::Null);
    assert_eq!((code, &refused["code"]), (1, &json!("not-on-forge")));
    assert!(refused["error"].as_str().unwrap().contains(&f.head));
    let to = format!("{}:refs/heads/before", f.head);
    f.git.run(&f.seed, ["push", "origin", &to]).unwrap();
    f.ok(&REOPEN, Value::Null);
}

/// #4531: the branch tip of an earlier removal counts too.
#[test]
fn a_place_is_not_opened_by_hand_while_the_forge_lacks_an_earlier_tip() {
    let f = Fixture::new();
    f.topic();
    f.free(KEY, turn("impl"));
    f.delete_topic();
    f.ok(&["remove", KEY], Value::Null);
    f.ok(&["make"], of(70));
    f.free(KEY, turn("impl"));
    f.ok(&["remove", KEY], Value::Null);
    let (code, refused) = f.call(&REOPEN, Value::Null);
    assert_eq!((code, &refused["code"]), (1, &json!("not-on-forge")));
    assert!(refused["error"].as_str().unwrap().contains(&f.head));
    f.git.run(&f.seed, ["push", "origin", "topic"]).unwrap();
    f.ok(&REOPEN, Value::Null);
}

/// The mark as a removal before this change wrote it: it names only the first file.
fn unname_salvage(f: &Fixture) {
    let path = f.root.join("work/.tasks/.removed-demo-12");
    let mut mark: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    for list in ["saved", "files"] {
        mark.as_object_mut().unwrap().remove(list).unwrap();
    }
    fs::write(path, mark.to_string()).unwrap();
}

/// Review of #4821: a pipe in the place of a saved patch is reported and never read.
#[test]
fn a_pipe_in_the_place_of_a_salvage_is_not_read() {
    let f = Fixture::new();
    let worker = dir(&f.ok(&["make"], make()));
    fs::write(worker.join("src/draft"), "save this edit").unwrap();
    f.free(KEY, turn("impl"));
    let saved = f.ok(&["remove", KEY, "--salvage"], Value::Null);
    let patch = PathBuf::from(saved["salvage"].as_str().unwrap());
    unname_salvage(&f);
    fs::remove_file(&patch).unwrap();
    assert!(
        Command::new("mkfifo")
            .arg(&patch)
            .status()
            .unwrap()
            .success()
    );
    let (code, refused) = f.call(&REOPEN, Value::Null);
    assert_eq!((code, &refused["code"]), (1, &json!("not-on-forge")));
    let name = patch.file_name().unwrap().to_str().unwrap();
    assert!(refused["error"].as_str().unwrap().contains(name));
}

/// Review of #4821: a commit message can name the salvage of another task.
#[test]
fn a_commit_message_names_no_file_of_a_salvage() {
    for (named, pipe) in [(true, false), (false, false), (false, true)] {
        let f = Fixture::new();
        let src = dir(&f.ok(&["make"], make())).join("src");
        let salvage = f.root.join("work/salvage");
        fs::create_dir_all(&salvage).unwrap();
        let other = salvage.join("task-demo-12-99-20261224T000000Z.patch");
        let head = f.head(src.parent().unwrap());
        let text = format!(
            "# hgl-ai salvage of task demo-12#99 at 20261224T000000Z\n# staged changes against {head}\n"
        );
        fs::write(&other, text).unwrap();
        let message = format!("mine\n\n# staged patch: {}\n", other.display());
        commit(&f.git, &src, "mine", "mine", &message);
        fs::write(src.join("draft"), "draft").unwrap();
        f.free(KEY, turn("impl"));
        let saved = f.ok(&["remove", KEY, "--salvage"], Value::Null);
        let patch = PathBuf::from(saved["salvage"].as_str().unwrap());
        let held = fs::read_to_string(&patch).unwrap();
        assert!(held.contains("\n# staged patch: "), "{held}");
        if !named {
            unname_salvage(&f);
        }
        if pipe {
            fs::remove_file(&other).unwrap();
            let made = Command::new("mkfifo").arg(&other).status().unwrap();
            assert!(made.success());
        }
        let (_, refused) = f.call(&REOPEN, Value::Null);
        let why = refused["error"].as_str().unwrap();
        assert!(why.contains(patch.file_name().unwrap().to_str().unwrap()));
        assert!(!why.contains("task-demo-12-99"), "{why}");
    }
}

/// Review of #4821: so is a pipe in the place of the separate patch of staged changes.
#[test]
fn a_pipe_in_the_place_of_a_staged_patch_is_reported() {
    let f = Fixture::new();
    let src = dir(&f.ok(&["make"], make())).join("src");
    fs::write(src.join("base"), "staged only").unwrap();
    f.git.run(&src, ["add", "base"]).unwrap();
    fs::write(src.join("base"), "unstaged instead").unwrap();
    f.free(KEY, turn("impl"));
    let saved = f.ok(&["remove", KEY, "--salvage"], Value::Null);
    let patch = PathBuf::from(saved["salvage"].as_str().unwrap());
    let text = fs::read_to_string(&patch).unwrap();
    let staged = text
        .lines()
        .find_map(|l| l.strip_prefix("# staged patch: "));
    let staged = PathBuf::from(staged.unwrap());
    unname_salvage(&f);
    fs::remove_file(&staged).unwrap();
    let made = Command::new("mkfifo").arg(&staged).status().unwrap();
    assert!(made.success());
    // Once with the outer patch, which names it, and once without.
    for _ in 0..2 {
        let (code, refused) = f.call(&REOPEN, Value::Null);
        assert_eq!((code, &refused["code"]), (1, &json!("not-on-forge")));
        let name = staged.file_name().unwrap().to_str().unwrap();
        assert!(refused["error"].as_str().unwrap().contains(name));
        let _ = fs::remove_file(&patch);
    }
    fs::remove_file(&staged).unwrap();
    f.ok(&REOPEN, Value::Null);
}

#[test]
fn free_in_use_names_the_holder_when_error_is_redacted() {
    let f = Fixture::new();
    let repo = format!("AKIA{}", "0".repeat(16));
    testing::remote(&f.git, &f.root, &repo);
    let key = format!("host-a={repo}=12");
    let holder = json!({
        "kind": "turn",
        "seat": {
            "kind": "worker",
            "role": "impl",
            "repo": repo,
            "issue": 12
        },
        "turn": format!("20261219T103000Z-host-a-impl-{repo}-12-1-1")
    });
    let ask = json!({
        "task": {"repo": repo, "issue": 12},
        "create": {
            "kind": "implement",
            "title": "Fix",
            "delivery": {"seq": 3, "stream_created": 42}
        },
        "user": holder
    });
    let tree = dir(&f.ok(&["make"], ask));

    let (code, refused) = f.call(&["free"], json!({"key": key, "user": build()}));
    assert_eq!((code, &refused["code"]), (1, &json!("in-use")), "{refused}");
    assert_eq!(refused["holder"], holder, "{refused}");
    let error = refused["error"].as_str().unwrap();
    assert!(!error.contains(&repo), "{error}");
    assert!(error.contains("[redacted]"), "{error}");

    assert_eq!(f.free(&key, holder), true);
    let build_ask = json!({
        "task": {"repo": repo, "issue": 12},
        "at": f.head(&tree),
        "user": build()
    });
    f.ok(&["make"], build_ask);
    let (code, refused) = f.call(&["free"], json!({"key": key, "user": turn("impl")}));
    assert_eq!((code, &refused["code"]), (1, &json!("in-use")), "{refused}");
    assert_eq!(refused["holder"], build(), "{refused}");
}

#[test]
fn health_rejects_malformed_request_before_decoding_and_reports_ok_on_binary() {
    let f = Fixture::new();
    fs::create_dir_all(f.root.join("work")).unwrap();

    // Healthy binary run via `tree health --json`.
    let (code, v) = f.call(&["health"], Value::Null);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["unit"], "tree");
    let checks = v["checks"].as_array().unwrap();
    assert!(checks.iter().all(|c| c["level"] == "ok"), "{v}");

    // `--request -` with malformed JSON returns Usage (exit 2), not parse failure (1).
    for args in [
        &["tree", "health", "--request", "-"][..],
        &["tree", "health", "--json", "--request", "-"][..],
        &["health", "--request", "-"][..],
        &["health", "extra"][..],
    ] {
        let mut cmd = Command::new(binary());
        cmd.env("HGL_AI_HOST_FILE", f.root.join("host.toml"))
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        if let Some(mut input) = child.stdin.take() {
            let _ = write!(input, "{{not valid json");
        }
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(out.stdout.is_empty(), "{args:?}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("usage: tree health [--json]"),
            "{args:?}: {err}"
        );
    }
}
