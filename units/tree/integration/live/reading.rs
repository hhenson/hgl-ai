//! A turn that only reads gets the commit that it names, wherever the writer's tree stands
//! (hgl-ai#8146).
use super::*;

fn review(role: &str, at: &str) -> Value {
    json!({"task":task(),"user":turn(role),"at":at})
}

/// What a user of the checkout can see of it.
fn look(f: &Fixture, tree: &Path) -> [String; 4] {
    let src = tree.join("src");
    let git = |args: &[&str]| f.git.run(&src, args.iter().copied()).unwrap();
    [
        git(&["rev-parse", "HEAD"]),
        git(&["symbolic-ref", "HEAD"]),
        git(&["status", "--porcelain", "--untracked-files=all"]),
        fs::read_to_string(tree.join("task.json")).unwrap(),
    ]
}

/// The writer's tree, one commit ahead of the pushed `f.head`, with an edit and a new file.
fn ahead(f: &Fixture) -> PathBuf {
    let tree = f.topic();
    let src = tree.join("src");
    commit(&f.git, &src, "next", "not pushed", "next");
    fs::write(src.join("topic"), "edited").unwrap();
    fs::write(src.join("draft"), "new").unwrap();
    tree
}

#[test]
fn a_review_gets_its_commit_where_the_writers_tree_is_ahead() {
    for edited in [false, true] {
        let f = Fixture::new();
        let tree = ahead(&f);
        let draft = tree.join("src/draft");
        if !edited {
            f.git.run(&tree.join("src"), ["reset", "--hard"]).unwrap();
            fs::remove_file(&draft).unwrap();
        }
        f.free(KEY, turn("impl"));
        let before = look(&f, &tree);
        assert_ne!(f.head(&tree), f.head);

        let made = f.ok(&["make"], review("review", &f.head));
        let read = dir(&made);
        assert_eq!(made["key"], KEY);
        // The record is the reader's own, and not the writer's.
        assert_eq!(made["file"]["review"], true);
        for name in ["head", "base", "main", "start"] {
            assert_eq!(made["file"][name], f.head, "{name}");
        }
        assert!(made["file"].get("branch").is_none());
        assert_ne!(read, tree);
        assert_eq!(f.head(&read), f.head);
        assert_eq!(fs::read_to_string(read.join("src/topic")).unwrap(), "here");
        assert!(!read.join("src/draft").exists() && !read.join("src/next").exists());

        assert!(!tree.join("user.json").exists());
        assert_eq!(f.free(KEY, turn("review")), true);
        assert_eq!(look(&f, &tree), before);
        assert_eq!(
            fs::read_to_string(draft).ok().as_deref(),
            edited.then_some("new")
        );
    }
}

#[test]
fn a_writers_turn_and_a_review_go_on_together() {
    let f = Fixture::new();
    // The writer has its tree, and its turn goes on while the review is prepared.
    let tree = ahead(&f);
    let before = look(&f, &tree);
    let read = dir(&f.ok(&["make"], review("review", &f.head)));
    assert_eq!(f.head(&read), f.head);
    assert_eq!(look(&f, &tree), before);

    let row = &f.ok(&["list"], Value::Null)[0];
    assert_eq!(row["user"], turn("impl"));
    assert_eq!(row["reads"], json!([{"path":read,"user":turn("review")}]));

    // Each ends by itself, and a request that comes again finds its own tree.
    assert_eq!(f.free(KEY, turn("impl")), true);
    let again = f.ok(&["make"], review("review", &f.head));
    assert_eq!((dir(&again), &again["reused"]), (read, &json!(true)));
    f.err(&["remove", KEY, "--salvage"], Value::Null, "in-use");
    let mut ask = make();
    ask["create"]["branch"] = "topic".into();
    f.git.run(&tree.join("src"), ["reset", "--hard"]).unwrap();
    fs::remove_file(tree.join("src/draft")).unwrap();
    assert_eq!(dir(&f.ok(&["make"], ask)), tree);
    assert_eq!(f.free(KEY, turn("review")), true);
    let row = &f.ok(&["list"], Value::Null)[0];
    assert_eq!(row["user"], turn("impl"));
}

#[test]
fn a_writer_and_a_review_can_be_prepared_at_once() {
    let f = Fixture::new();
    f.topic();
    f.free(KEY, turn("impl"));
    let mut write = make();
    write["create"]["branch"] = "topic".into();
    let asks = [write, review("review", &f.base)];
    let gate = std::sync::Barrier::new(asks.len());
    let made = std::thread::scope(|s| {
        let calls = asks.map(|ask| {
            let (f, gate) = (&f, &gate);
            s.spawn(move || {
                gate.wait();
                f.ok(&["make"], ask)
            })
        });
        calls.map(|call| call.join().unwrap())
    });
    assert_eq!(f.head(&dir(&made[0])), f.head);
    assert_eq!(f.head(&dir(&made[1])), f.base);
}

#[test]
fn two_readers_of_one_head_do_not_see_each_others_files() {
    for worked in [true, false] {
        let f = Fixture::new();
        if worked {
            f.topic();
            f.free(KEY, turn("impl"));
        }
        let one = dir(&f.ok(&["make"], review("review", &f.head)));
        fs::write(one.join("src/scratch"), "one").unwrap();
        let two = dir(&f.ok(&["make"], review("review-final", &f.head)));
        assert_ne!(one, two);
        assert!(!two.join("src/scratch").exists());
        assert_eq!(
            (f.head(&one), f.head(&two)),
            (f.head.clone(), f.head.clone())
        );
        f.free(KEY, turn("review-final"));
        assert!(one.join("src/scratch").exists());
        f.free(KEY, turn("review"));
    }
}

/// No writer: the first reader has the task's tree and the second one its own. Whichever is
/// freed first, a second turn of the seat that still reads gets neither.
#[test]
fn a_second_turn_of_a_reader_is_refused_in_both_orders_of_freeing() {
    for (freed, reads) in [("review", "review-final"), ("review-final", "review")] {
        let f = Fixture::new();
        let first = dir(&f.ok(&["make"], review("review", &f.head)));
        let other = dir(&f.ok(&["make"], review("review-final", &f.head)));
        assert_ne!(first, other);
        let held = if reads == "review" { first } else { other };
        let mut second = review(reads, &f.head);
        second["user"]["turn"] = format!("20261219T104500Z-{reads}").into();
        f.err(&["make"], second.clone(), "in-use");
        assert_eq!(f.free(KEY, turn(freed)), true);
        f.err(&["make"], second.clone(), "in-use");
        // The first turn still finds its tree, and the seat is free after it.
        assert_eq!(dir(&f.ok(&["make"], review(reads, &f.head))), held);
        assert_eq!(f.free(KEY, turn(reads)), true);
        f.ok(&["make"], second.clone());
        assert_eq!(f.free(KEY, second["user"].clone()), true);
    }
}

/// The reviewer of another task is another seat, though its role is the same.
#[test]
fn a_reviewer_of_another_task_is_no_second_turn_of_the_seat() {
    let f = Fixture::new();
    let first = dir(&f.ok(&["make"], review("review", &f.head)));
    let mut ask = review("review", &f.head);
    ask["user"]["seat"]["issue"] = 13.into();
    let other = dir(&f.ok(&["make"], ask.clone()));
    assert_ne!(first, other);
    // Another turn of the first seat is told of that seat's reader, and both stay (hgl-ai#8485).
    let mut next = turn("review");
    next["turn"] = json!("20261219T104500Z-review");
    let (_, said) = f.call(&["free"], json!({"key":KEY,"user":next}));
    assert_eq!(
        (&said["code"], &said["holder"]),
        (&json!("in-use"), &turn("review"))
    );
    assert!(first.join("user.json").is_file() && other.join("user.json").is_file());
    assert_eq!(f.free(KEY, ask["user"].clone()), true);
    assert_eq!(f.free(KEY, turn("review")), true);
}

/// Both reviewers have one role, so the second one's tree has the name of the first one's own.
#[test]
fn a_reader_asks_again_while_another_tasks_reviewer_has_the_second_tree() {
    let f = Fixture::new();
    let first = dir(&f.ok(&["make"], review("review", &f.head)));
    let mut ask = review("review", &f.head);
    ask["user"]["seat"]["issue"] = 13.into();
    let other = dir(&f.ok(&["make"], ask.clone()));
    assert_ne!(first, other);
    for (ask, held) in [(review("review", &f.head), &first), (ask.clone(), &other)] {
        let again = f.ok(&["make"], ask);
        assert_eq!((&dir(&again), &again["reused"]), (held, &json!(true)));
    }

    // Another turn of either seat is refused, and both commands name the turn of its seat.
    for holder in [turn("review"), ask["user"].clone()] {
        let mut second = review("review", &f.head);
        second["user"] = holder.clone();
        second["user"]["turn"] = "20261219T104500Z-review".into();
        let (code, said) = f.call(&["make"], second.clone());
        assert_eq!((code, &said["code"]), (1, &json!("in-use")));
        let text = said["error"].as_str().unwrap().replace('\\', "");
        assert!(text.starts_with(&holder.to_string()), "{text}");
        let (code, said) = f.call(&["free"], json!({"key":KEY,"user":second["user"]}));
        assert_eq!((code, &said["code"]), (1, &json!("in-use")));
        assert_eq!(said["holder"], holder);
    }
    assert_eq!(f.free(KEY, turn("review")), true);
    assert_eq!(f.free(KEY, ask["user"].clone()), true);
    assert!(!first.join("user.json").exists() && !other.join("user.json").exists());
}

/// A seat reads in a topic of its own, such as the architect's for a sign-off.
#[test]
fn a_topic_that_reads_has_a_tree_of_its_own() {
    let f = Fixture::new();
    let tree = ahead(&f);
    let user = json!({"kind":"turn","turn":"20261219T103000Z-architect",
        "seat":{"kind":"topic","name":"architect","repo":"demo","issue":12}});
    let ask = json!({"task":task(),"user":user,"at":f.head});
    let read = dir(&f.ok(&["make"], ask));
    assert_ne!(read, tree);
    assert_eq!(f.head(&read), f.head);
    assert_eq!(f.free(KEY, user), true);
}

/// The next round finds the tree of the last one, and nothing that was left in it.
#[test]
fn a_readers_tree_follows_to_the_next_head() {
    let f = Fixture::new();
    let tree = f.topic();
    f.free(KEY, turn("impl"));
    let read = dir(&f.ok(&["make"], review("review", &f.head)));
    let src = read.join("src");
    fs::write(src.join("draft"), "left").unwrap();
    commit(&f.git, &src, "own", "left", "left");
    f.free(KEY, turn("review"));
    let head = f.rebase_topic();
    let made = f.ok(&["make"], review("review", &head));
    assert_eq!((dir(&made), &made["reused"]), (read.clone(), &json!(true)));
    assert_eq!(f.head(&read), head);
    assert!(!src.join("draft").exists() && !src.join("own").exists());
    f.free(KEY, turn("review"));
    assert_eq!(f.head(&tree), f.head);

    // One that cannot be used is made again.
    fs::remove_file(read.join("task.json")).unwrap();
    fs::remove_file(src.join(".git")).unwrap();
    let made = f.ok(&["make"], review("review", &head));
    assert_eq!((dir(&made), &made["reused"]), (read.clone(), &json!(false)));
    assert_eq!(f.head(&read), head);
}

/// A lock of Git that may still be held is not cleared, and a damaged index stays so: every
/// later reset would fail.
#[test]
fn a_readers_tree_that_cannot_be_reset_is_made_again() {
    for locked in [true, false] {
        let f = Fixture::new();
        f.topic();
        f.free(KEY, turn("impl"));
        let read = dir(&f.ok(&["make"], review("review", &f.head)));
        let src = read.join("src");
        let index = ["rev-parse", "--path-format=absolute", "--git-path", "index"];
        let index = PathBuf::from(f.git.run(&src, index).unwrap().trim());
        let held = locked.then(|| fs::File::create(index.with_extension("lock")).unwrap());
        if !locked {
            fs::write(&index, "damaged").unwrap();
        }
        assert!(f.git.run(&src, ["reset", "--hard", "HEAD"]).is_err());

        // While the reader has it, it stays.
        assert_eq!(f.call(&["make"], review("review", &f.head)).0, 1);
        assert!(read.join("user.json").is_file() && src.join("topic").is_file());
        f.free(KEY, turn("review"));
        assert!(read.join("task.json").is_file() && src.join(".git").is_file());
        let made = f.ok(&["make"], review("review", &f.base));
        assert_eq!((dir(&made), &made["reused"]), (read.clone(), &json!(false)));
        assert_eq!(f.head(&read), f.base);
        drop(held);
    }
}

/// The reader has its tree, and asks again after a push replaced the commit.
#[test]
fn a_refused_request_leaves_what_the_reader_has_in_its_tree() {
    let f = Fixture::new();
    f.topic();
    f.free(KEY, turn("impl"));
    let read = dir(&f.ok(&["make"], review("review", &f.head)));
    fs::write(read.join("src/scratch"), "mine").unwrap();
    fs::write(read.join("src/topic"), "edited").unwrap();
    f.rebase_topic();
    f.err(&["make"], review("review", &f.head), "not-clean");
    assert_eq!(f.head(&read), f.head);
    assert!(read.join("user.json").is_file());
    let text = |name: &str| fs::read_to_string(read.join("src").join(name)).unwrap();
    assert_eq!(
        (text("scratch"), text("topic")),
        ("mine".into(), "edited".into())
    );
    assert_eq!(f.free(KEY, turn("review")), true);
}

/// The bridge asks for each turn that a stop may have cut, until one is named (claims.rs).
#[test]
fn a_free_by_another_turn_of_the_seat_names_the_reader() {
    for writes in [true, false] {
        let f = Fixture::new();
        f.topic();
        let read = dir(&f.ok(&["make"], review("review", &f.head)));
        if !writes {
            f.free(KEY, turn("impl"));
        }
        let mut other = turn("review");
        other["turn"] = json!("20261219T104500Z-review");
        let ask = json!({"key":KEY,"user":other});
        let (_, said) = f.call(&["free"], ask);
        assert_eq!(
            (&said["code"], &said["holder"]),
            (&json!("in-use"), &turn("review"))
        );
        assert!(read.join("user.json").is_file());
        assert_eq!(f.free(KEY, turn("review")), true);
        if !writes {
            assert_eq!(f.free(KEY, other), false);
        }
    }
}

/// A commit that the forge no longer has on a branch is none to review.
#[test]
fn a_reader_gets_no_commit_that_left_the_forge() {
    let f = Fixture::new();
    f.topic();
    f.free(KEY, turn("impl"));
    f.rebase_topic();
    f.err(&["make"], review("review", &f.head), "not-clean");
    assert!(f.ok(&["list"], Value::Null)[0].get("reads").is_none());
}

/// A reader's tree holds no work, so the removal of the place takes it, with what is in it.
#[test]
fn the_removal_of_the_place_takes_the_readers_trees() {
    for salvage in [false, true] {
        let f = Fixture::new();
        let tree = f.topic();
        let read = dir(&f.ok(&["make"], review("review", &f.head)));
        fs::write(read.join("src/draft"), "left").unwrap();
        fs::write(read.join("notes"), "left").unwrap();
        f.err(&["remove", KEY], Value::Null, "in-use");
        f.free(KEY, turn("impl"));
        f.err(&["remove", KEY], Value::Null, "in-use");
        f.free(KEY, turn("review"));
        let mut words = vec!["remove", KEY];
        if salvage {
            // What is ignored fits in no patch: the place is kept whole.
            let src = tree.join("src");
            let exclude = f.root.join("work/clones/demo/info/exclude");
            fs::create_dir_all(exclude.parent().unwrap()).unwrap();
            fs::write(exclude, "secret\n").unwrap();
            fs::write(src.join("secret"), "keep").unwrap();
            words.push("--salvage");
        }
        let removed = f.ok(&words, Value::Null);
        assert_eq!(removed["trees"], json!([]));
        assert!(!read.exists() && !tree.exists());
        if salvage {
            let kept = PathBuf::from(removed["salvage"].as_str().unwrap());
            assert_eq!(
                fs::read_to_string(kept.join("demo-12/src/secret")).unwrap(),
                "keep"
            );
            assert!(!kept.join("demo-12-read-review").exists());
        } else {
            assert_eq!(removed["salvage"], Value::Null);
        }
        let clone = f.root.join("work/clones/demo");
        let left = f.git.run(&clone, ["worktree", "list"]).unwrap();
        assert!(!left.contains("demo-12-read-review"), "{left}");
    }
}
