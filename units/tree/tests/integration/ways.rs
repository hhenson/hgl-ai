//! The ways past a stall (hgl-ai#4780), each from the stalled state to the work going on.
//! The operator's command is the bridge's or the builder's, which run `remove --salvage`.
use super::*;

const SALVAGE: [&str; 3] = ["remove", KEY, "--salvage"];

/// The error of a command that fails, which must name `way`.
fn stalled(f: &Fixture, args: &[&str], request: Value, way: &str) {
    let (code, v) = f.call(args, request);
    assert_eq!(code, 1, "{args:?} {v}");
    let why = v["error"].as_str().unwrap();
    assert!(why.contains(way), "{args:?} {why}");
}
const REMOVE: &str = "`hgl-ai bridge override tree remove host-a=demo=12 --reason TEXT`";

/// The operator removes the place of `key`, which goes to salvage whole.
fn kept(f: &Fixture, key: &str) -> PathBuf {
    let gone = f.ok(&["remove", key, "--salvage"], Value::Null);
    let kept = PathBuf::from(gone["salvage"].as_str().unwrap());
    assert_eq!(kept.parent(), Some(f.root.join("work/salvage").as_path()));
    let note: Value = serde_json::from_slice(&fs::read(kept.join("kept.json")).unwrap()).unwrap();
    assert_eq!(note["key"], key);
    assert!(!note["why"].as_str().unwrap().is_empty());
    f.err(&["remove", key, "--salvage"], Value::Null, "gone");
    kept
}

/// The issue was closed and opened again: the task goes on in a new place.
fn goes_on(f: &Fixture, life: u64) -> PathBuf {
    f.err(&["make"], make(), "removed");
    stalled(
        f,
        &["make"],
        make(),
        "close its issue and open it again, or run `hgl-ai tree reopen host-a=demo=12",
    );
    let made = f.ok(&["make"], of(life));
    assert_eq!(made["reused"], false);
    assert_eq!(made["file"]["branch"], "q12-fix");
    assert_eq!(made["file"].get("local_branch"), None);
    dir(&made)
}

fn with_identity(args: &[&str]) -> Vec<String> {
    let all = testing::IDENTITY.iter().chain(args);
    all.map(|a| a.to_string()).collect()
}

/// Neither a rebase that stopped nor an ignored file fits in a patch. The branch is free
/// again each time, also with more than one kept checkout of the task.
#[test]
fn a_stopped_rebase_and_an_ignored_file() {
    let f = Fixture::new();
    let mut ask = make();
    let mut tree = dir(&f.ok(&["make"], ask.clone()));
    for life in [70, 71, 72] {
        let src = tree.join("src");
        let other = commit(&f.git, &src, "base", "other", "other");
        f.git.run(&src, ["reset", "--hard", "HEAD~1"]).unwrap();
        let mine = commit(&f.git, &src, "base", "mine", "mine");
        let stopped = f.git.output(&src, with_identity(&["rebase", &other]));
        assert!(!stopped.unwrap().ok);
        fs::write(src.join(".gitignore"), "ignored\n").unwrap();
        fs::write(src.join("ignored"), "keep me").unwrap();
        f.free(KEY, turn("impl"));
        stalled(&f, &["make"], ask, REMOVE);
        stalled(&f, &["remove", KEY], Value::Null, REMOVE);

        let src = kept(&f, KEY).join("demo#12/src");
        assert_eq!(fs::read_to_string(src.join("ignored")).unwrap(), "keep me");
        tree = goes_on(&f, life);
        ask = of(life);
        assert_eq!(f.head(&tree), f.base);
        // Git still knows the kept checkout, and its rebase.
        f.git
            .run(&src, with_identity(&["rebase", "--abort"]))
            .unwrap();
        assert_eq!(fs::read_to_string(src.join("base")).unwrap(), "mine");
        assert_eq!(f.head(src.parent().unwrap()), mine);
    }
}

#[test]
fn a_record_that_cannot_be_read() {
    for name in ["demo#12/task.json", "demo#12/user.json", "life.json"] {
        let f = Fixture::new();
        let tree = dir(&f.ok(&["make"], make()));
        let place = tree.parent().unwrap();
        fs::write(tree.join("src/draft"), "draft").unwrap();
        f.free(KEY, turn("impl"));
        fs::write(place.join(name), "{").unwrap();
        stalled(&f, &["make"], make(), REMOVE);
        stalled(&f, &["remove", KEY], Value::Null, REMOVE);
        // It hides no tree from the operator, and neither does a stray file.
        fs::write(place.with_file_name("notes.txt"), "stray").unwrap();
        let rows = f.ok(&["list"], Value::Null);
        assert_eq!(rows.as_array().unwrap().len(), 1, "{rows}");
        assert_eq!(rows[0]["key"], KEY);

        let saved = kept(&f, KEY);
        assert_eq!(fs::read_to_string(saved.join(name)).unwrap(), "{");
        let draft = saved.join("demo#12/src/draft");
        assert_eq!(fs::read_to_string(draft).unwrap(), "draft");
        goes_on(&f, 70);
    }
}

#[test]
fn a_partial_tree_with_a_file_of_another() {
    let f = Fixture::new();
    let debug = dir(&f.ok(&["copy"], copy("debug", &f.head)));
    f.free(&format!("{KEY}=debug"), turn("debug"));
    fs::remove_file(debug.join("task.json")).unwrap();
    fs::write(debug.join("handoff.md"), "keep").unwrap();
    stalled(&f, &["copy"], copy("debug", &f.head), REMOVE);
    let saved = kept(&f, KEY).join("demo#12-debug/handoff.md");
    assert_eq!(fs::read_to_string(saved).unwrap(), "keep");
    let mut next = copy("debug", &f.head);
    next["life"] = 70.into();
    assert_eq!(f.ok(&["copy"], next)["reused"], false);
}

#[test]
fn a_main_tree_that_is_not_clean() {
    let f = Fixture::new();
    let ask = json!({"kind":"main","repo":"demo","user":build()});
    let main = dir(&f.ok(&["make"], ask.clone()));
    fs::write(main.join("src/draft"), "draft").unwrap();
    f.free("host-a=demo", build());
    let way = "`hgl-ai build override tree-remove host-a=demo --reason TEXT`";
    stalled(&f, &["make"], ask.clone(), way);
    stalled(&f, &["remove", "host-a=demo"], Value::Null, way);
    let src = kept(&f, "host-a=demo").join("src");
    let made = f.ok(&["make"], ask);
    assert_eq!(made["reused"], false);
    assert_eq!(f.head(&main), f.base);
    let status = f.git.run(&src, ["status", "--porcelain"]).unwrap();
    assert_eq!(status, "?? draft\n");
}

#[test]
fn a_mark_that_cannot_be_read() {
    let f = Fixture::new();
    f.ok(&["make"], make());
    f.free(KEY, turn("impl"));
    f.ok(&["remove", KEY], Value::Null);
    let mark = f.root.join("work/.tasks/.removed-demo#12");
    fs::write(&mark, "{").unwrap();
    stalled(&f, &["make"], of(70), REMOVE);
    let gone = f.ok(&SALVAGE, Value::Null);
    let saved = gone["salvage"].as_str().unwrap();
    assert_eq!(fs::read_to_string(saved).unwrap(), "{");
    goes_on(&f, 70);
}

#[test]
fn a_removal_whose_journal_cannot_be_read() {
    let f = Fixture::new();
    let tree = dir(&f.ok(&["make"], make()));
    fs::write(tree.join("src/draft"), "draft").unwrap();
    f.free(KEY, turn("impl"));
    // Stop after the rename.
    let blocked = f.root.join("work/clones/demo/refs/heads/q12-fix.lock");
    fs::write(&blocked, "held").unwrap();
    f.err(&SALVAGE, Value::Null, "tree");
    fs::remove_file(blocked).unwrap();
    let places = f.root.join("work/.tasks");
    fs::write(places.join(".removed-demo#12"), "{").unwrap();
    fs::write(places.join(".retired-demo#12/.removal.json"), "{").unwrap();
    stalled(&f, &["remove", KEY], Value::Null, REMOVE);
    stalled(&f, &["make"], of(70), REMOVE);
    let draft = kept(&f, KEY).join("demo#12/src/draft");
    assert_eq!(fs::read_to_string(draft).unwrap(), "draft");
    goes_on(&f, 70);
}

/// A tree has one user, also where another record of its place is damaged.
#[test]
fn no_way_takes_a_tree_from_its_user() {
    let f = Fixture::new();
    let tree = dir(&f.ok(&["make"], make()));
    f.free(KEY, turn("impl"));
    f.ok(&["copy"], f.gate());
    fs::write(tree.join("user.json"), "{").unwrap();
    f.err(&SALVAGE, Value::Null, "in-use");
    let end = format!("`hgl-ai build override end {ID} --reason TEXT` ends it");
    stalled(&f, &SALVAGE, Value::Null, &end);
    f.free(&format!("{KEY}=gate"), build());
    kept(&f, KEY);
    goes_on(&f, 70);
}

/// Without the forge nothing is known of the work yet, and the place stays.
#[test]
fn a_forge_that_does_not_answer_moves_nothing() {
    let f = Fixture::new();
    let tree = dir(&f.ok(&["make"], make()));
    fs::write(tree.join("src/draft"), "draft").unwrap();
    f.free(KEY, turn("impl"));
    f.disconnect();
    f.err(&SALVAGE, Value::Null, "not-clean");
    assert!(tree.join("src/draft").is_file());
}

#[test]
fn a_checkout_on_another_branch() {
    let f = Fixture::new();
    let src = dir(&f.ok(&["make"], make())).join("src");
    f.git.run(&src, ["checkout", "-b", "other"]).unwrap();
    commit(&f.git, &src, "work", "work", "work");
    f.git.run(&src, ["push", "origin", "other"]).unwrap();
    f.free(KEY, turn("impl"));
    let way = "`hgl-ai bridge override tree set-branch host-a=demo=12 BRANCH --reason TEXT`";
    stalled(&f, &["make"], make(), way);
    f.ok(&["set-branch", KEY, "other"], Value::Null);
    assert_eq!(f.ok(&["make"], make())["file"]["branch"], "other");
}

#[test]
fn a_tree_of_v2_whose_files_no_patch_can_hold() {
    let f = Fixture::new();
    let legacy = f.root.join("work/worker/demo-12");
    fs::create_dir_all(legacy.join("src")).unwrap();
    fs::write(legacy.join("src/draft"), "draft").unwrap();
    let record = json!({"seat":"worker","repo":"demo","issue":12,"branch":"topic","base":"origin/main","created_at":"20261218T171000Z","start":f.head});
    fs::write(legacy.join("task.json"), record.to_string()).unwrap();
    let gone = f.ok(&["remove", "worker", "demo", "12"], Value::Null);
    assert_eq!(gone["key"], "host-a.worker.demo-12");
    assert!(!legacy.exists());
    let draft = Path::new(gone["salvage"].as_str().unwrap()).join("src/draft");
    assert_eq!(fs::read_to_string(draft).unwrap(), "draft");
    assert_eq!(f.ok(&["list"], Value::Null), json!([]));
}
