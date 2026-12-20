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
};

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
fn dir(v: &Value) -> PathBuf {
    PathBuf::from(v["dir"].as_str().unwrap())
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
            base,
            head,
        }
    }
    fn call(&self, args: &[&str], request: Value) -> (i32, Value) {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_tree"));
        cmd.env("HGL_AI_HOST_FILE", self.root.join("host.toml"))
            .env("GIT_CONFIG_GLOBAL", self.root.join("gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .arg("tree")
            .args(args)
            .arg("--json")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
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
fn one_place_across_turns_and_builds() {
    let f = Fixture::new();
    let first = f.ok(&["make"], make());
    assert_eq!(first["key"], KEY);
    let root = dir(&first);
    assert_eq!(root.file_name().unwrap(), "demo#12");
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
    let review = |at: &str| json!({"task":task(),"user":turn("review-final"),"at":at});
    f.err(&["make"], review(&f.head), "not-at-head");
    let edit = root.join("src/draft");
    fs::write(&edit, "draft").unwrap();
    f.err(&["make"], review(&f.base), "not-clean");
    f.err(&["set-branch", KEY, "q12-fix"], Value::Null, "not-clean");
    f.err(&["remove", KEY], Value::Null, "not-clean");
    fs::remove_file(edit).unwrap();
    assert_eq!(dir(&f.ok(&["make"], review(&f.base))), root);
    f.free(KEY, turn("review-final"));
    assert_eq!(dir(&f.ok(&["make"], next)), root);
    f.err(&["copy"], copy("test", &f.head), "in-use");
    f.free(KEY, build());
    f.git
        .run(&root.join("src"), ["checkout", "-b", "new-name"])
        .unwrap();
    f.git
        .run(&root.join("src"), ["push", "origin", "new-name"])
        .unwrap();
    f.ok(&["set-branch", KEY, "new-name"], Value::Null);
    assert_eq!(
        f.ok(&["list", "--local"], Value::Null)[0]["branch"],
        "new-name"
    );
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
fn copies_are_isolated_and_retired_together() {
    let f = Fixture::new();
    let worker = dir(&f.ok(&["make"], make()));
    fs::write(worker.join("build/out"), "original").unwrap();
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
        fs::write(path.join("build/out"), "own").unwrap();
        f.free(&key, turn(name));
        let again = f.ok(&["copy"], copy(name, &f.base));
        assert_eq!(again["reused"], true);
        assert_eq!(dir(&again), path);
        assert_eq!(f.head(&path), f.base);
        assert_eq!(fs::read_to_string(path.join("build/out")).unwrap(), "own");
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
        f.err(&["remove", KEY], Value::Null, "not-clean");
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
    assert_eq!(removed["trees"].as_array().unwrap().len(), 3);
    assert!(!worker.parent().unwrap().exists());
    assert_eq!(f.ok(&["list"], Value::Null), json!([]));
    f.err(&["remove", KEY], Value::Null, "gone");
    f.err(&["make"], make(), "removed");
    f.err(&["copy"], f.gate(), "removed");
    assert_eq!(f.free(KEY, turn("impl")), false);
}

#[test]
fn only_the_implementors_host_pins_reviews_to_the_working_head() {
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
    req["user"] = turn("impl");
    let worker = f.ok(&["make"], req);
    assert_eq!(dir(&worker), path);
    assert_eq!(worker["file"]["branch"], "topic");
    assert_eq!(f.head(&path), f.head);
    assert_eq!(fs::read_to_string(path.join("build/out")).unwrap(), "warm");
    f.free(KEY, turn("impl"));
    f.err(&["make"], review, "not-at-head");
    assert_eq!(f.head(&path), f.head);
    f.ok(&["remove", KEY], Value::Null);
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
fn merge_requires_full_commits_and_finished_gate_evidence() {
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
    for purpose in ["test", "debug"] {
        let mut req =
            json!({"purpose":purpose,"task":task(),"user":turn(purpose),"merge":f.merge()});
        f.err(&["copy"], req.clone(), "bad-request");
        req["from_build"] = ID.into();
        f.err(&["copy"], req.clone(), "bad-request");
        f.ok(&["copy"], copy(purpose, &f.head));
        f.free(&format!("{KEY}={purpose}"), turn(purpose));
    }
    f.ok(&["remove", KEY], Value::Null);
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
    f.err(&["remove", KEY], Value::Null, "not-clean");
    fs::write(src.join(".gitignore"), "ignored\n").unwrap();
    fs::write(src.join("ignored"), "keep me").unwrap();
    f.err(&["remove", KEY], Value::Null, "not-clean");
    assert_eq!(fs::read_to_string(src.join("ignored")).unwrap(), "keep me");
    assert_eq!(f.head(&path), private);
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
