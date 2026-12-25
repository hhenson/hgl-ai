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
    let note = format!("{}.json", kept.display());
    let note: Value = serde_json::from_slice(&fs::read(note).unwrap()).unwrap();
    assert_eq!(note["key"], key);
    assert!(!note["why"].as_str().unwrap().is_empty());
    assert_eq!(asked_again(f, key), gone);
    kept
}

/// The receipt that comes with the `gone` of a place that an earlier removal took. The error
/// names the saved work too, for a service that records the text alone.
fn asked_again(f: &Fixture, key: &str) -> Value {
    let (code, mut v) = f.call(&["remove", key, "--salvage"], Value::Null);
    assert_eq!(code, 1, "{v}");
    let receipt = v.as_object_mut().unwrap();
    assert_eq!(receipt.remove("code"), Some(json!("gone")));
    let why = receipt.remove("error").unwrap();
    let mut named = 0;
    for path in [&v["salvage"], &v["rest"], &v["kept"]["dir"]] {
        let Some(path) = path.as_str() else { continue };
        let path = Path::new(path).strip_prefix(f.root.join("work"));
        let path = path.unwrap().to_str().unwrap();
        assert!(why.as_str().unwrap().contains(path), "{why}");
        named += 1;
    }
    let none = why.as_str().unwrap().contains("saved no work");
    assert_eq!(none, named == 0, "{why}");
    v
}

/// The bridge stops after the removal and before it has the answer (hgl-ai#4950).
fn unheard(f: &Fixture, key: &str) {
    let mut cmd = f.command(&["remove", key, "--salvage"]);
    let cmd = cmd.stdout(Stdio::null()).stderr(Stdio::null());
    assert!(cmd.status().unwrap().success());
}

#[test]
fn a_lost_answer_is_told_again() {
    const MAIN: &str = "host-a=demo";
    for (key, whole) in [(KEY, false), (KEY, true), (MAIN, true)] {
        let f = Fixture::new();
        let main = json!({"kind":"main","repo":"demo","user":build()});
        let (ask, user) = if key == MAIN {
            (main, build())
        } else {
            (make(), turn("impl"))
        };
        let tree = dir(&f.ok(&["make"], ask.clone()));
        fs::write(tree.join("src/draft"), "draft").unwrap();
        if whole && key == KEY {
            // No patch holds an ignored file.
            fs::write(tree.join("src/.gitignore"), "ignored\n").unwrap();
            fs::write(tree.join("src/ignored"), "ignored").unwrap();
        }
        f.free(key, user);
        unheard(&f, key);
        assert!(!tree.exists());
        let told = asked_again(&f, key);
        assert_eq!(told["key"], key);
        assert!(told["freed_bytes"].is_u64(), "{told}");
        let salvage = Path::new(told["salvage"].as_str().unwrap());
        assert_eq!(salvage.is_dir(), whole);
        let draft = match (whole, key) {
            (false, _) => salvage.to_owned(),
            (true, MAIN) => salvage.join("src/draft"),
            (true, _) => salvage.join("demo#12/src/draft"),
        };
        assert!(fs::read_to_string(draft).unwrap().contains("draft"));
        // A request at a task's end hears of no saved work, and changes no answer.
        let (code, plain) = f.call(&["remove", key], Value::Null);
        assert_eq!((code, &plain["code"]), (1, &json!("gone")));
        assert!(plain.get("salvage").is_none(), "{plain}");
        assert_eq!(asked_again(&f, key), told);
        if key == KEY {
            f.err(&["make"], ask, "removed");
            continue;
        }
        // A stop just before the end leaves main's journal. What tells the answer holds no
        // later main tree, and the next removal has its own.
        let places = tree.parent().unwrap();
        fs::copy(places.join(".gone-demo"), places.join(".removed-demo")).unwrap();
        assert_eq!(asked_again(&f, key), told);
        assert_eq!(f.ok(&["make"], ask)["reused"], false);
        f.free(key, build());
        let next = f.ok(&["remove", key], Value::Null);
        assert!(next["salvage"].is_null(), "{next}");
        assert_eq!(asked_again(&f, key), next);
    }
}

/// Copies of files beside a clean checkout are saved work too.
#[test]
fn a_lost_answer_with_copies_alone_names_them() {
    let f = Fixture::new();
    let tree = dir(&f.ok(&["make"], make()));
    fs::write(tree.join("measured.txt"), "42 ms").unwrap();
    f.free(KEY, turn("impl"));
    unheard(&f, KEY);
    let told = asked_again(&f, KEY);
    assert!(told["salvage"].is_null(), "{told}");
    assert_eq!(told["kept"]["files"], json!(["demo#12/measured.txt"]));
    let copy = dir(&told["kept"]).join("demo#12/measured.txt");
    assert_eq!(fs::read_to_string(copy).unwrap(), "42 ms");
}

/// The bridge stops before the command: the retry is the first that asks tree. Its mark
/// makes no removed place of one that was never there.
#[test]
fn a_place_that_was_never_there_is_not_gone() {
    for key in [KEY, "host-a=demo"] {
        for plain in [false, true] {
            let f = Fixture::new();
            if plain {
                // Whoever ends a task needs no more than that no place is there.
                f.err(&["remove", key], Value::Null, "gone");
            }
            for _ in 0..2 {
                f.err(&["remove", key, "--salvage"], Value::Null, "no-place");
            }
            f.err(&["remove", key], Value::Null, "gone");
            if key != KEY {
                continue;
            }
            f.err(&["make"], make(), "removed");
            // Once a later life had a place, its removal is told.
            f.ok(&["make"], of(70));
            f.free(KEY, turn("impl"));
            let first = f.ok(&SALVAGE, Value::Null);
            assert_eq!(asked_again(&f, KEY), first);
        }
    }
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

/// No record says which life ended: a request of any life can be a late one. The operator
/// deals with what was saved, and opens the place.
fn opened_by_hand(f: &Fixture, saved: &Path) {
    let way = "only `hgl-ai tree reopen host-a=demo=12 --reason TEXT`";
    for life in [70, 71, 72] {
        f.err(&["make"], of(life), "removed");
        stalled(f, &["make"], of(life), way);
    }
    stalled(f, &REOPEN, Value::Null, "unsaved work in salvage/");
    fs::rename(saved, f.root.join("dealt-with")).unwrap();
    f.ok(&REOPEN, Value::Null);
    assert_eq!(f.ok(&["make"], of(72))["reused"], false);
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
    for name in ["demo#12/task.json", "life.json"] {
        let f = Fixture::new();
        f.ok(&["make"], of(70));
        f.free(KEY, turn("impl"));
        f.ok(&["remove", KEY], Value::Null);
        // The mark of life 70 stays beside the place of the next one.
        let tree = dir(&f.ok(&["make"], of(71)));
        let place = tree.parent().unwrap();
        fs::write(tree.join("src/draft"), "draft").unwrap();
        fs::write(place.join("kept.json"), "theirs").unwrap();
        f.free(KEY, turn("impl"));
        fs::write(place.join(name), "{").unwrap();
        stalled(&f, &["make"], of(71), REMOVE);
        stalled(&f, &["remove", KEY], Value::Null, REMOVE);
        // It hides no tree from the operator, and neither does a stray file.
        fs::write(place.with_file_name("notes.txt"), "stray").unwrap();
        let rows = f.ok(&["list"], Value::Null);
        assert_eq!(rows.as_array().unwrap().len(), 1, "{rows}");
        assert_eq!(rows[0]["key"], KEY);

        let saved = kept(&f, KEY);
        let read = |name: &str| fs::read_to_string(saved.join(name)).unwrap();
        assert_eq!(read(name), "{");
        assert_eq!(read("demo#12/src/draft"), "draft");
        assert_eq!(read("kept.json"), "theirs");
        f.err(&["make"], of(71), "removed");
        if name == "life.json" {
            opened_by_hand(&f, &saved);
        } else {
            goes_on(&f, 72);
        }
    }
}

/// The life of a place that stands is not that of the mark beside it. Without a mark it is
/// not the first one either, once a request numbered it.
#[test]
fn a_place_that_lost_the_record_of_its_life() {
    for earlier in [false, true] {
        let f = Fixture::new();
        if earlier {
            f.ok(&["make"], of(70));
            f.free(KEY, turn("impl"));
            f.ok(&["remove", KEY], Value::Null);
        }
        let tree = dir(&f.ok(&["make"], of(71)));
        f.free(KEY, turn("impl"));
        fs::remove_file(tree.with_file_name("life.json")).unwrap();
        stalled(&f, &["make"], of(71), REMOVE);
        stalled(&f, &["remove", KEY], Value::Null, REMOVE);
        let saved = kept(&f, KEY);
        opened_by_hand(&f, &saved);
    }
}

/// A mark that lost the number or is gone opens the place to no request.
#[test]
fn a_mark_that_lost_the_life() {
    for gone in [false, true] {
        let f = Fixture::new();
        f.ok(&["make"], of(70));
        f.free(KEY, turn("impl"));
        f.ok(&["remove", KEY], Value::Null);
        let path = f.root.join("work/.tasks/.removed-demo#12");
        if gone {
            fs::remove_file(&path).unwrap();
            stalled(&f, &["make"], of(70), REMOVE);
            f.err(&SALVAGE, Value::Null, "gone");
        } else {
            let mut mark: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            mark.as_object_mut().unwrap().remove("life");
            fs::write(&path, mark.to_string()).unwrap();
        }
        let way = "only `hgl-ai tree reopen host-a=demo=12 --reason TEXT`";
        for life in [70, 71] {
            stalled(&f, &["make"], of(life), way);
        }
        f.ok(&REOPEN, Value::Null);
        assert_eq!(f.ok(&["make"], of(71))["reused"], false);
    }
}

/// The first life has no number, but its removal leaves a trace beside the mark.
#[test]
fn a_first_life_whose_mark_is_lost() {
    for bare in [false, true] {
        let f = Fixture::new();
        f.ok(&["make"], make());
        f.free(KEY, turn("impl"));
        f.ok(&["remove", KEY], Value::Null);
        let mark = f.root.join("work/.tasks/.removed-demo#12");
        fs::remove_file(&mark).unwrap();
        if bare {
            // What earlier versions wrote for a place that was never made.
            fs::write(&mark, json!({"key":KEY}).to_string()).unwrap();
            stalled(&f, &["make"], of(70), REMOVE);
            let gone = f.ok(&SALVAGE, Value::Null);
            fs::remove_file(gone["salvage"].as_str().unwrap()).unwrap();
        } else {
            stalled(&f, &["make"], make(), REMOVE);
            f.err(&SALVAGE, Value::Null, "gone");
        }
        f.err(&["make"], make(), "removed");
        f.ok(&REOPEN, Value::Null);
        assert_eq!(f.ok(&["make"], make())["reused"], false);
    }
}

/// The receipt names an index of the patches. Each of them must be there before the only
/// other copy goes.
#[test]
fn a_removal_that_lost_a_patch() {
    for lost in [
        "patch",
        "patch for a directory",
        "index",
        "index for a directory",
        "end of the index",
    ] {
        let f = Fixture::new();
        let tree = dir(&f.ok(&["make"], make()));
        let test = dir(&f.ok(&["copy"], copy("test", &f.head)));
        for dir in [&tree, &test] {
            fs::write(dir.join("src/draft"), "draft").unwrap();
        }
        fs::write(tree.join("measured.txt"), "42 ms").unwrap();
        f.free(KEY, turn("impl"));
        f.free(&format!("{KEY}=test"), turn("test"));
        let lock = f.root.join("work/clones/demo/refs/heads/q12-fix.lock");
        fs::write(&lock, "held").unwrap();
        f.err(&SALVAGE, Value::Null, "tree");
        fs::remove_file(&lock).unwrap();
        let mark = fs::read(f.root.join("work/.tasks/.removed-demo#12")).unwrap();
        let mark: Value = serde_json::from_slice(&mark).unwrap();
        let index = &mark["result"]["salvage"];
        let patches = fs::read(index.as_str().unwrap()).unwrap();
        let patches: Value = serde_json::from_slice(&patches).unwrap();
        let patch = Path::new(patches[KEY].as_str().unwrap());
        let other = &patches[format!("{KEY}=test")];
        let index = Path::new(index.as_str().unwrap());
        let of_index = lost.contains("index");
        let gone = if of_index { index } else { patch };
        fs::remove_file(gone).unwrap();
        match lost {
            "patch for a directory" => fs::create_dir(gone).unwrap(),
            "index for a directory" => {
                fs::create_dir(gone).unwrap();
                fs::write(gone.join("held"), "held").unwrap();
            }
            "end of the index" => fs::write(gone, "{").unwrap(),
            _ => {}
        }
        stalled(&f, &["remove", KEY], Value::Null, REMOVE);
        let gone = f.ok(&SALVAGE, Value::Null);
        // A new index names all that is left of them.
        let named = fs::read(gone["salvage"].as_str().unwrap()).unwrap();
        let named: Value = serde_json::from_slice(&named).unwrap();
        let named = named.as_object().unwrap();
        let damaged = named
            .iter()
            .filter(|(name, _)| name.starts_with("damaged: "));
        let damaged: Vec<_> = damaged.map(|(_, path)| path).collect();
        if matches!(lost, "index for a directory" | "end of the index") {
            assert_eq!(damaged, [&json!(index)]);
        } else {
            assert!(damaged.is_empty(), "{damaged:?}");
        }
        let left = if of_index { patch } else { index };
        assert_eq!(named.len(), 2 + damaged.len(), "{named:?}");
        let named: Vec<_> = named.values().collect();
        assert!(named.contains(&other) && named.contains(&&json!(left)));
        // The copies of files beside the checkouts are still named.
        assert_eq!(gone["kept"]["files"], json!(["demo#12/measured.txt"]));
        let kept = Path::new(gone["rest"].as_str().unwrap());
        for name in ["demo#12", "demo#12-test"] {
            let draft = kept.join(name).join("src/draft");
            assert_eq!(fs::read_to_string(draft).unwrap(), "draft");
        }
        goes_on(&f, 70);
    }
}

/// A directory in place of the mark moves before the next mark is there. A stop on either
/// side of the next mark leaves the way to it, also after a plain request.
#[test]
fn a_renewal_of_a_mark_that_was_cut_short() {
    for plain in [false, true] {
        let f = Fixture::new();
        f.ok(&["make"], of(70));
        f.free(KEY, turn("impl"));
        f.ok(&["remove", KEY], Value::Null);
        let places = f.root.join("work/.tasks");
        let mark = places.join(".removed-demo#12");
        let moved = f.root.join("work/salvage/mark-demo#12-abc123/mark.json");
        fs::create_dir_all(&moved).unwrap();
        fs::write(moved.join("held"), "held").unwrap();
        fs::remove_file(&mark).unwrap();
        let number = json!({"life":70,"moving":[moved]}).to_string();
        let numbered = places.join(".life-demo#12");
        fs::write(&numbered, &number).unwrap();
        stalled(&f, &["make"], of(70), REMOVE);
        if plain {
            f.err(&["remove", KEY], Value::Null, "gone");
            f.err(&["remove", KEY], Value::Null, "gone");
        }
        let gone = f.ok(&SALVAGE, Value::Null);
        assert_eq!(gone["salvage"], json!(moved));
        f.err(&SALVAGE, Value::Null, "gone");
        // The next mark is there, and the renewal is not over.
        let renewed = fs::read(&mark).unwrap();
        fs::write(&numbered, &number).unwrap();
        if plain {
            f.err(&["remove", KEY], Value::Null, "gone");
        }
        assert_eq!(f.ok(&SALVAGE, Value::Null), gone);
        assert_eq!(fs::read(&mark).unwrap(), renewed);
        f.err(&SALVAGE, Value::Null, "gone");
        opened_by_hand(&f, &moved);
    }
}

/// A damaged mark that is a file is linked first, and saved once.
#[test]
fn a_renewal_that_stopped_before_the_next_mark() {
    let f = Fixture::new();
    f.ok(&["make"], of(70));
    f.free(KEY, turn("impl"));
    f.ok(&["remove", KEY], Value::Null);
    let places = f.root.join("work/.tasks");
    let mark = places.join(".removed-demo#12");
    fs::write(&mark, "{").unwrap();
    let saved = f.root.join("work/salvage/mark-demo#12-abc123/mark.json");
    fs::create_dir_all(saved.parent().unwrap()).unwrap();
    fs::hard_link(&mark, &saved).unwrap();
    let number = json!({"life":70,"moving":[saved]});
    fs::write(places.join(".life-demo#12"), number.to_string()).unwrap();
    let gone = f.ok(&SALVAGE, Value::Null);
    assert_eq!(gone["salvage"], json!(saved));
    assert_eq!(fs::read_to_string(&saved).unwrap(), "{");
    opened_by_hand(&f, &saved);
}

/// The same while a removal is being finished. Only the operator's receipt names the
/// directory, and `reopen` waits for it after either.
#[test]
fn a_directory_in_place_of_the_mark_of_a_stopped_removal() {
    for plain in [false, true] {
        let f = Fixture::new();
        f.ok(&["make"], make());
        f.free(KEY, turn("impl"));
        let lock = f.root.join("work/clones/demo/refs/heads/q12-fix.lock");
        fs::write(&lock, "held").unwrap();
        f.err(&["remove", KEY], Value::Null, "tree");
        let mark = f.root.join("work/.tasks/.removed-demo#12");
        fs::remove_file(&mark).unwrap();
        fs::create_dir(&mark).unwrap();
        fs::write(mark.join("held"), "held").unwrap();
        f.err(&["remove", KEY], Value::Null, "tree");
        fs::remove_file(&lock).unwrap();
        let new: Value = serde_json::from_slice(&fs::read(&mark).unwrap()).unwrap();
        let moved = &new["result"]["mark"];
        assert!(Path::new(moved.as_str().unwrap()).join("held").is_file());
        let gone = if plain {
            f.ok(&["remove", KEY], Value::Null)
        } else {
            f.ok(&SALVAGE, Value::Null)
        };
        assert!(gone["salvage"].is_null(), "{gone}");
        assert_eq!(gone.get("mark"), (!plain).then_some(moved));
        stalled(&f, &REOPEN, Value::Null, "unsaved work in salvage/");
        goes_on(&f, 70);
    }
}

/// A later life goes on beside the place that was kept whole before it, and settles nothing
/// of it: an opening by hand still waits.
#[test]
fn a_kept_place_of_an_earlier_life_still_counts() {
    let f = Fixture::new();
    f.ok(&["make"], of(70));
    f.free(KEY, turn("impl"));
    f.ok(&["remove", KEY], Value::Null);
    let tree = dir(&f.ok(&["make"], of(71)));
    fs::write(tree.join("src/draft"), "draft").unwrap();
    f.free(KEY, turn("impl"));
    fs::write(tree.join("task.json"), "{").unwrap();
    let saved = kept(&f, KEY);
    goes_on(&f, 72);
    f.free(KEY, turn("impl"));
    f.ok(&["remove", KEY], Value::Null);
    stalled(
        &f,
        &REOPEN,
        Value::Null,
        "unsaved work in salvage/kept-demo#12-",
    );
    fs::rename(saved, f.root.join("dealt-with")).unwrap();
    f.ok(&REOPEN, Value::Null);
    assert_eq!(f.ok(&["make"], of(72))["reused"], false);
}

/// A mark that lost `saved` still lists each file. A later life takes that list over, also
/// where only the separate patch of staged changes is left.
#[test]
fn a_staged_patch_of_an_earlier_life_still_counts() {
    let f = Fixture::new();
    let src = dir(&f.ok(&["make"], make())).join("src");
    fs::write(src.join("base"), "staged only").unwrap();
    f.git.run(&src, ["add", "base"]).unwrap();
    f.git
        .run(&src, ["restore", "--source=HEAD", "--worktree", "base"])
        .unwrap();
    f.free(KEY, turn("impl"));
    let gone = f.ok(&SALVAGE, Value::Null);
    let patch = Path::new(gone["salvage"].as_str().unwrap());
    let text = fs::read_to_string(patch).unwrap();
    let mut lines = text.lines();
    let staged = lines.find_map(|line| line.strip_prefix("# staged patch: "));
    let staged = Path::new(staged.unwrap());
    let path = f.root.join("work/.tasks/.removed-demo#12");
    let mut mark: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    mark.as_object_mut().unwrap().remove("saved").unwrap();
    fs::write(&path, mark.to_string()).unwrap();
    fs::remove_file(patch).unwrap();

    goes_on(&f, 70);
    f.free(KEY, turn("impl"));
    f.ok(&["remove", KEY], Value::Null);
    let name = staged.file_name().unwrap().to_str().unwrap();
    let left = format!("unsaved work in salvage/{name}");
    stalled(&f, &REOPEN, Value::Null, &left);
    fs::remove_file(staged).unwrap();
    f.ok(&REOPEN, Value::Null);
}

/// Links beside the checkout, which a removal names and does not copy. Each name takes about
/// 1.4 KB in a record.
fn many_links(tree: &Path, count: usize) {
    for n in 0..count {
        let name = format!("{n:04}{}", "\u{1}".repeat(236));
        std::os::unix::fs::symlink("nowhere", tree.join(name)).unwrap();
    }
}

/// The answer of a removal with a long list fits in what the bridge reads. It names the
/// directory of the copies, and the mark at `path` has the 800 files that were left.
fn short_answer(gone: &Value, path: &Path) {
    assert!(gone.to_string().len() < 64 << 10);
    let mark: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    let listed = &mark["result"]["kept"];
    assert_eq!(listed["files"], json!(["demo#12/measured.txt"]));
    assert_eq!(listed["left"].as_array().unwrap().len(), 800);
    assert_eq!(gone["kept"], json!({"dir":listed["dir"]}));
    assert!(dir(&gone["kept"]).join("demo#12/measured.txt").is_file());
}

/// The record of a removal can be long. Each of its references outlives the removal and the
/// later lives, whose removals have long lists too.
#[test]
fn a_long_record_loses_no_saved_work() {
    let f = Fixture::new();
    let tree = dir(&f.ok(&["make"], make()));
    let src = tree.join("src");
    fs::write(src.join("base"), "staged only").unwrap();
    f.git.run(&src, ["add", "base"]).unwrap();
    f.git
        .run(&src, ["restore", "--source=HEAD", "--worktree", "base"])
        .unwrap();
    fs::write(tree.join("measured.txt"), "42 ms").unwrap();
    many_links(&tree, 800);
    f.free(KEY, turn("impl"));
    let gone = f.ok(&SALVAGE, Value::Null);
    let path = f.root.join("work/.tasks/.removed-demo#12");
    assert!(fs::metadata(&path).unwrap().len() > 1 << 20);
    short_answer(&gone, &path);
    assert!(gone.get("rest").is_none(), "the place was kept");
    assert_eq!(asked_again(&f, KEY), gone);
    let patch = Path::new(gone["salvage"].as_str().unwrap());
    let text = fs::read_to_string(patch).unwrap();
    let mut lines = text.lines();
    let staged = lines.find_map(|line| line.strip_prefix("# staged patch: "));
    let staged = Path::new(staged.unwrap());
    fs::remove_file(patch).unwrap();

    let mut tree = goes_on(&f, 70);
    for life in [71, 72] {
        fs::write(tree.join("measured.txt"), "43 ms").unwrap();
        many_links(&tree, 800);
        f.free(KEY, turn("impl"));
        let gone = f.ok(&["remove", KEY], Value::Null);
        short_answer(&gone, &path);
        tree = dir(&f.ok(&["make"], of(life)));
    }
    f.free(KEY, turn("impl"));
    f.ok(&["remove", KEY], Value::Null);
    // The history names each directory of copies, and not every file again.
    let mark = fs::read(&path).unwrap();
    assert!(mark.len() < 1 << 20);
    let mark: Value = serde_json::from_slice(&mark).unwrap();
    let opened = mark["opened"].as_array().unwrap();
    assert_eq!(opened.len(), 3);
    for record in opened {
        let copies = record["after"]["result"]["kept"].as_object().unwrap();
        assert_eq!(copies.len(), 1);
        let copies = Path::new(copies["dir"].as_str().unwrap());
        assert!(copies.join("demo#12/measured.txt").is_file());
    }
    let name = staged.file_name().unwrap().to_str().unwrap();
    let left = format!("unsaved work in salvage/{name}");
    stalled(&f, &REOPEN, Value::Null, &left);
    fs::remove_file(staged).unwrap();
    f.ok(&REOPEN, Value::Null);
}

/// More names than a record takes: nothing is removed before the operator has the place kept
/// whole.
#[test]
fn a_place_with_too_many_files_to_list() {
    let f = Fixture::new();
    let tree = dir(&f.ok(&["make"], make()));
    many_links(&tree, 3000);
    f.free(KEY, turn("impl"));
    stalled(&f, &["remove", KEY], Value::Null, REMOVE);
    // Work that takes two patches, of which none is written.
    let src = tree.join("src");
    fs::write(src.join("base"), "staged only").unwrap();
    f.git.run(&src, ["add", "base"]).unwrap();
    f.git
        .run(&src, ["restore", "--source=HEAD", "--worktree", "base"])
        .unwrap();
    let saved = kept(&f, KEY);
    for entry in fs::read_dir(f.root.join("work/salvage")).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        assert!(name.starts_with("kept-demo#12-"), "{name}");
    }
    let note = fs::read_to_string(format!("{}.json", saved.display())).unwrap();
    assert!(note.contains("too many to list"), "{note}");
    // Beside the links are `src` and the records.
    let saved = saved.join("demo#12");
    assert!(fs::read_dir(&saved).unwrap().count() > 3000);
    let staged = ["diff", "--cached", "--name-only"];
    let staged = f.git.run(&saved.join("src"), staged).unwrap();
    assert_eq!(staged, "base\n");
    goes_on(&f, 70);
}

/// The patch of the first tree is written before the second one stops the salvage. The place
/// holds that work too, but the patch does not stay behind unnamed.
#[test]
fn a_patch_of_a_salvage_that_stopped_is_named() {
    let f = Fixture::new();
    let tree = dir(&f.ok(&["make"], make()));
    let debug = dir(&f.ok(&["copy"], copy("debug", &f.head)));
    fs::write(tree.join("src/draft"), "draft").unwrap();
    f.free(KEY, turn("impl"));
    f.free(&format!("{KEY}=debug"), turn("debug"));
    fs::write(debug.join("task.json"), "{").unwrap();
    let saved = kept(&f, KEY);
    let draft = saved.join("demo#12/src/draft");
    assert_eq!(fs::read_to_string(draft).unwrap(), "draft");
    let note = fs::read(format!("{}.json", saved.display())).unwrap();
    let note: Value = serde_json::from_slice(&note).unwrap();
    let files = note["files"].as_array().unwrap();
    assert_eq!(files.len(), 1, "{note}");
    let patch = Path::new(files[0]["path"].as_str().unwrap());
    let text = fs::read_to_string(patch).unwrap();
    assert!(text.contains("+draft"), "{text}");
    fs::rename(&saved, f.root.join("dealt-with")).unwrap();
    let name = patch.file_name().unwrap().to_str().unwrap();
    let left = format!("unsaved work in salvage/{name}");
    stalled(&f, &REOPEN, Value::Null, &left);
    fs::remove_file(patch).unwrap();
    f.ok(&REOPEN, Value::Null);
}

/// The first request of the next life can be for a copy.
#[test]
fn a_copy_finishes_a_removal_that_was_cut_short() {
    let f = Fixture::new();
    f.ok(&["make"], make());
    f.free(KEY, turn("impl"));
    let lock = f.root.join("work/clones/demo/refs/heads/q12-fix.lock");
    fs::write(&lock, "held").unwrap();
    f.err(&["remove", KEY], Value::Null, "tree");
    fs::remove_file(&lock).unwrap();
    let mut next = copy("debug", &f.head);
    next["life"] = 70.into();
    assert_eq!(f.ok(&["copy"], next)["reused"], false);
}

/// A FIFO in place of a file stops nobody who holds the locks.
#[test]
fn a_checkout_whose_link_is_a_fifo() {
    let f = Fixture::new();
    let src = dir(&f.ok(&["make"], make())).join("src");
    fs::write(src.join("draft"), "draft").unwrap();
    f.free(KEY, turn("impl"));
    let link = src.join(".git");
    fs::remove_file(&link).unwrap();
    assert!(
        Command::new("mkfifo")
            .arg(&link)
            .status()
            .unwrap()
            .success()
    );
    stalled(&f, &["remove", KEY], Value::Null, REMOVE);
    let draft = kept(&f, KEY).join("demo#12/src/draft");
    assert_eq!(fs::read_to_string(draft).unwrap(), "draft");
    goes_on(&f, 70);
}

/// The first command reports the lock. The next one clears it where nobody has it, and
/// else leaves the branch.
#[test]
fn a_removal_that_cannot_delete_its_branch() {
    for held in [false, true] {
        let f = Fixture::new();
        let tree = dir(&f.ok(&["make"], make()));
        fs::write(tree.join("src/draft"), "draft").unwrap();
        f.free(KEY, turn("impl"));
        let branch = f.root.join("work/clones/demo/refs/heads/q12-fix");
        let lock = branch.with_extension("lock");
        let file = fs::File::create(&lock).unwrap();
        let file = held.then_some(file);
        stalled(&f, &SALVAGE, Value::Null, REMOVE);
        stalled(&f, &["make"], of(70), REMOVE);
        let gone = f.ok(&SALVAGE, Value::Null);
        let patch = fs::read_to_string(gone["salvage"].as_str().unwrap()).unwrap();
        assert!(patch.contains("draft"), "{patch}");
        assert_eq!((lock.exists(), branch.exists()), (held, held));
        f.err(&SALVAGE, Value::Null, "gone");
        if let Some(file) = file {
            drop(file);
            fs::remove_file(&lock).unwrap();
        }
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
    f.ok(&["make"], of(70));
    f.free(KEY, turn("impl"));
    f.ok(&["remove", KEY], Value::Null);
    let mark = f.root.join("work/.tasks/.removed-demo#12");
    // Each damaged mark is saved, also two at the same second.
    let saved = ["{", "["].map(|text| {
        fs::write(&mark, text).unwrap();
        stalled(&f, &["make"], of(70), REMOVE);
        let gone = f.ok(&SALVAGE, Value::Null);
        PathBuf::from(gone["salvage"].as_str().unwrap())
    });
    assert_eq!(fs::read_to_string(&saved[0]).unwrap(), "{");
    assert_eq!(fs::read_to_string(&saved[1]).unwrap(), "[");
    // Nor does a directory in its place hold the task.
    fs::remove_file(&mark).unwrap();
    fs::create_dir(&mark).unwrap();
    stalled(&f, &["make"], of(70), REMOVE);
    let gone = f.ok(&SALVAGE, Value::Null);
    let saved = Path::new(gone["salvage"].as_str().unwrap());
    assert!(saved.is_dir() && mark.is_file());
    opened_by_hand(&f, saved);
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
    let saved = kept(&f, KEY);
    let draft = saved.join("demo#12/src/draft");
    assert_eq!(fs::read_to_string(draft).unwrap(), "draft");
    opened_by_hand(&f, &saved);
}

/// A tree has one user, also where the record of it is damaged: a build or a test run may
/// still work there.
#[test]
fn no_way_takes_a_tree_from_its_user() {
    let f = Fixture::new();
    let tree = dir(&f.ok(&["make"], make()));
    f.free(KEY, turn("impl"));
    f.ok(&["copy"], f.gate());
    let end = format!("`hgl-ai build override end {ID} --reason TEXT` ends it");
    stalled(&f, &SALVAGE, Value::Null, &end);
    f.free(&format!("{KEY}=gate"), build());

    let user = tree.join("user.json");
    fs::write(&user, "{").unwrap();
    let free = json!({"key":KEY,"user":turn("impl")});
    let asks: [(&[&str], Value); 4] = [
        (&["free"], free),
        (&["make"], make()),
        (&["remove", KEY], Value::Null),
        (&SALVAGE, Value::Null),
    ];
    for (args, ask) in asks {
        f.err(args, ask.clone(), "user-unknown");
        let way = format!("`hgl-ai tree override release {KEY} --at unreadable --reason TEXT`");
        stalled(&f, args, ask, &way);
    }
    assert!(user.is_file() && tree.join("src/README").is_file());
    f.ok(&release(KEY, "unreadable"), Value::Null);
    assert_eq!(f.ok(&["make"], make())["reused"], true);
}

const WHY: &str = "the bridge lost the turn";
fn release<'a>(key: &'a str, at: &'a str) -> [&'a str; 7] {
    ["override", "release", key, "--at", at, "--reason", WHY]
}

/// The turn's edits stay, and the next user has the tree.
#[test]
fn a_claim_that_stayed_is_released_by_hand() {
    let f = Fixture::new();
    let lost = turn("impl");
    let id = lost["turn"].as_str().unwrap();
    f.err(&release(KEY, id), Value::Null, "not-held");
    let tree = dir(&f.ok(&["make"], make()));
    fs::write(tree.join("src/draft"), "draft").unwrap();
    let mut next = make();
    next["user"]["turn"] = "20261219T113000Z-next".into();
    f.err(&["make"], next.clone(), "in-use");
    let way = format!("`hgl-ai tree override release {KEY} --at {id} --reason TEXT`");
    stalled(&f, &["make"], next.clone(), &way);

    let done = f.ok(&release(KEY, id), Value::Null);
    assert_eq!(done["way"], "release");
    assert_eq!((&done["key"], &done["at"]), (&json!(KEY), &json!(id)));
    assert_eq!((&done["user"], &done["reason"]), (&lost, &json!(WHY)));
    assert!(done.get("kept").is_none(), "{done}");
    let record = |n: u32| -> Value {
        let path = f
            .root
            .join(format!("work/.tasks/demo#12/released/{n}.json"));
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    };
    assert_eq!(record(1), done);
    assert!(!tree.join("user.json").exists());
    assert_eq!(fs::read_to_string(tree.join("src/draft")).unwrap(), "draft");

    // After a lost answer it says so, and it does not touch the next user's claim.
    let (code, again) = f.call(&release(KEY, id), Value::Null);
    assert_eq!((code, &again["code"]), (1, &json!("not-held")));
    let told = again["error"].as_str().unwrap();
    let when = done["released_at"].as_str().unwrap();
    assert!(told.contains(id) && told.contains(when), "{told}");
    assert_eq!(f.ok(&["make"], next.clone())["reused"], true);
    for at in [id, "unreadable"] {
        f.err(&release(KEY, at), Value::Null, "in-use");
    }
    let second = f.ok(&release(KEY, "20261219T113000Z-next"), Value::Null);
    assert_eq!((record(1), record(2)), (done, second));

    // The records hold no removal.
    fs::remove_file(tree.join("src/draft")).unwrap();
    f.ok(&["remove", KEY], Value::Null);
}

#[test]
fn a_build_s_claim_on_a_gate_or_main_tree_is_released() {
    let f = Fixture::new();
    f.ok(&["make"], make());
    f.ok(&["copy"], f.gate());
    let gate = format!("{KEY}=gate");
    assert_eq!(f.ok(&release(&gate, ID), Value::Null)["user"], build());
    // The task's own tree keeps its user.
    f.err(&release(&gate, ID), Value::Null, "not-held");
    assert_eq!(f.free(KEY, turn("impl")), true);

    let main = json!({"kind":"main","repo":"demo","user":build()});
    let ask = release("host-a=demo", ID);
    f.ok(&["make"], main.clone());
    assert_eq!(f.ok(&ask, Value::Null)["user"], build());
    assert_eq!(f.ok(&["make"], main)["reused"], true);
    f.ok(&ask, Value::Null);
    f.ok(&["remove", "host-a=demo"], Value::Null);
}

#[test]
fn a_claim_that_cannot_be_read_is_kept_whole() {
    let f = Fixture::new();
    let tree = dir(&f.ok(&["make"], make()));
    let user = tree.join("user.json");
    fs::write(&user, "{").unwrap();
    let id = turn("impl")["turn"].as_str().unwrap().to_owned();
    f.err(&release(KEY, &id), Value::Null, "user-unknown");
    let done = f.ok(&release(KEY, "unreadable"), Value::Null);
    assert!(done.get("user").is_none(), "{done}");
    let kept = Path::new(done["kept"].as_str().unwrap());
    assert!(kept.starts_with(f.root.join("work/salvage")));
    assert_eq!(fs::read_to_string(kept).unwrap(), "{");
    assert!(!user.exists());
    f.err(&release(KEY, "unreadable"), Value::Null, "not-held");
    assert_eq!(f.ok(&["make"], make())["reused"], true);
}

#[test]
fn a_release_names_its_claim_and_its_reason() {
    let f = Fixture::new();
    let tree = dir(&f.ok(&["make"], make()));
    let id = turn("impl")["turn"].as_str().unwrap().to_owned();
    let asks: [&[&str]; 5] = [
        &["override", "release", KEY, "--reason", WHY],
        &["override", "release", KEY, "--at", &id],
        &["override", "release", KEY, "--at", &id, "--reason", " "],
        &["override", "release", KEY, "--at", "impl", "--reason", WHY],
        &[
            "override",
            "release",
            "host-b=demo=12",
            "--at",
            &id,
            "--reason",
            WHY,
        ],
    ];
    for ask in asks {
        f.err(ask, Value::Null, "bad-request");
    }
    assert!(tree.join("user.json").is_file());
}

/// A process that waits for its input until it is let go.
struct Waits(std::process::Child);
impl Waits {
    fn start(cwd: &Path, out: Stdio) -> Self {
        let mut cmd = Command::new("cat");
        let cmd = cmd.current_dir(cwd).stdin(Stdio::piped()).stdout(out);
        Self(cmd.spawn().unwrap())
    }
    fn end(mut self) {
        drop(self.0.stdin.take());
        assert!(self.0.wait().unwrap().success());
    }
}

#[test]
fn a_tree_in_which_a_process_runs_keeps_its_claim() {
    let f = Fixture::new();
    let tree = dir(&f.ok(&["make"], make()));
    let id = turn("impl")["turn"].as_str().unwrap().to_owned();
    let log = tree.join("tmp/log");
    for writes in [false, true] {
        let process = if writes {
            Waits::start(&f.root, fs::File::create(&log).unwrap().into())
        } else {
            Waits::start(&tree.join("src"), Stdio::null())
        };
        let (code, v) = f.call(&release(KEY, &id), Value::Null);
        assert_eq!((code, &v["code"]), (1, &json!("running")), "{v}");
        process.end();
    }
    assert!(tree.join("user.json").is_file());
    assert!(!tree.with_file_name("released").exists());
    // One beside the tree is not in it.
    let beside = Waits::start(tree.parent().unwrap(), Stdio::null());
    f.ok(&release(KEY, &id), Value::Null);
    beside.end();
}

/// Without the forge nothing is known of the work yet, and the place stays.
#[test]
fn a_forge_that_does_not_answer_moves_nothing() {
    let f = Fixture::new();
    let tree = dir(&f.ok(&["make"], make()));
    let src = tree.join("src");
    fs::write(src.join("draft"), "draft").unwrap();
    f.free(KEY, turn("impl"));
    f.disconnect();
    f.err(&SALVAGE, Value::Null, "not-clean");
    // Nor where another step fails before the forge is asked.
    fs::write(tree.join("task.json"), "{").unwrap();
    f.err(&SALVAGE, Value::Null, "not-clean");
    assert!(src.join("draft").is_file());
    fs::rename(f.root.join("offline"), f.root.join("demo.git")).unwrap();
    kept(&f, KEY);
    goes_on(&f, 70);
}

/// Nor does a place whose survey needs no forge.
#[test]
fn a_place_without_work_waits_for_the_forge_too() {
    for main in [false, true] {
        let f = Fixture::new();
        let (key, tree) = if main {
            let ask = json!({"kind":"main","repo":"demo","user":build()});
            let tree = dir(&f.ok(&["make"], ask));
            f.free("host-a=demo", build());
            ("host-a=demo", tree)
        } else {
            let tree = dir(&f.ok(&["copy"], f.gate()));
            f.free(&format!("{KEY}=gate"), build());
            (KEY, tree)
        };
        f.disconnect();
        f.err(&["remove", key, "--salvage"], Value::Null, "not-clean");
        assert!(tree.join("src/README").is_file());
        fs::rename(f.root.join("offline"), f.root.join("demo.git")).unwrap();
        let gone = f.ok(&["remove", key, "--salvage"], Value::Null);
        assert!(gone["salvage"].is_null() && !tree.exists());
    }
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

/// Stopped before its rename, or just behind it: the retry ends the same move.
#[test]
fn a_kept_tree_of_v2_whose_move_was_cut_short() {
    for moved in [false, true] {
        let f = Fixture::new();
        let seat = f.root.join("work/worker");
        let legacy = seat.join("demo-12");
        let kept = f.root.join("work/salvage/kept-demo-12-abc123");
        let at = if moved { &kept } else { &legacy };
        fs::create_dir_all(&seat).unwrap();
        fs::create_dir_all(&kept).unwrap();
        fs::create_dir_all(at.join("src")).unwrap();
        fs::write(at.join("src/draft"), "draft").unwrap();
        let journal = seat.join(".keeping.demo-12.json");
        let record = json!({"result":{"key":"host-a.worker.demo-12","dir":legacy,"salvage":kept},"kept":kept,"why":"stopped"});
        fs::write(&journal, record.to_string()).unwrap();
        let gone = f.ok(&["remove", "worker", "demo", "12"], Value::Null);
        assert_eq!(gone["salvage"], json!(kept));
        assert!(!legacy.exists() && !journal.exists());
        assert_eq!(fs::read_to_string(kept.join("src/draft")).unwrap(), "draft");
        f.err(&["remove", "worker", "demo", "12"], Value::Null, "gone");
    }
}
