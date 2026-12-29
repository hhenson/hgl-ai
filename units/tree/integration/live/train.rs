//! A train gate fast-forwards the published base to the exact staged tip (#6021).
use super::*;

fn train(f: &Fixture, word: &str, tip: &str) -> Value {
    let mut ask = onto(f, word, &f.base);
    ask["merge"]["head"] = tip.into();
    ask
}

fn discard(f: &Fixture, tip: &str) {
    drop_staged(f, tip);
    let origin = f.root.join("demo.git");
    f.git.run(&origin, ["prune"]).unwrap();
    assert!(!f.git.check(&origin, ["cat-file", "-e", tip]).unwrap());
}

#[test]
fn a_train_gate_checks_out_the_exact_tip_and_rechecks_on_reuse() {
    for (word, key) in [("make", KEY.to_owned()), ("copy", format!("{KEY}=gate"))] {
        let f = Fixture::new();
        let tip = staged(&f);
        let ask = train(&f, word, &tip);
        let made = f.ok(&[word], ask.clone());
        let tree = dir(&made);
        assert_eq!(made["file"]["main"], f.base);
        assert_eq!(made["file"]["start"], tip);
        assert_eq!(f.head(&tree), tip);
        let actual = f.git.run(&tree.join("src"), ["write-tree"]).unwrap();
        let expected = f.git.run(&f.seed, ["rev-parse", "HEAD^{tree}"]).unwrap();
        assert_eq!(actual, expected);
        discard(&f, &tip);
        assert_eq!(f.free(&key, build()), true);
        f.err(&[word], ask.clone(), "not-clean");
        assert_eq!(f.head(&tree), tip);
        let mut fresh = ask;
        fresh["task"]["issue"] = 13.into();
        f.err(&[word], fresh, "not-clean");
        let next = f.ok(&[word], onto(&f, word, &f.base));
        assert_eq!(next["reused"], true);
        assert!(tree.join("src/topic").exists());
        assert!(!tree.join("src/ahead").exists());
        f.free(&key, build());
        f.ok(&["remove", KEY], Value::Null);
    }
}

#[test]
fn a_train_needs_the_exact_remote_name_and_commit() {
    let f = Fixture::new();
    let tip = staged(&f);
    let origin = f.root.join("demo.git");
    let name = kept(&tip);
    // Both a suffix match in ls-remote and a stale tracking ref say T.
    f.git
        .run(&origin, ["update-ref", &format!("refs/other/{name}"), &tip])
        .unwrap();
    drop_staged(&f, &tip);
    let primary = dir(&f.ok(&["make"], onto(&f, "make", &f.base)));
    f.free(KEY, build());
    let clone = f.root.join("work/clones/demo");
    f.git.run(&clone, ["fetch", "origin", &tip]).unwrap();
    f.git
        .run(
            &clone,
            ["update-ref", &format!("refs/remotes/origin/{name}"), &tip],
        )
        .unwrap();
    for word in ["make", "copy"] {
        f.err(&[word], train(&f, word, &tip), "not-clean");
    }
    f.git.run(&origin, ["update-ref", &name, &f.base]).unwrap();
    for word in ["make", "copy"] {
        f.err(&[word], train(&f, word, &tip), "not-clean");
    }
    assert!(primary.join("src/topic").exists());
    assert!(!primary.join("src/ahead").exists());
}

#[test]
fn a_staged_tag_pointing_to_main_is_no_commit_even_once_fetched() {
    let f = Fixture::new();
    let mut args = testing::IDENTITY.to_vec();
    args.extend(["tag", "-a", "candidate", "-m", "candidate", "main"]);
    f.git.run(&f.seed, args).unwrap();
    let tag = f.git.run(&f.seed, ["rev-parse", "candidate"]).unwrap();
    let tag = tag.trim();
    f.git
        .run(
            &f.seed,
            ["push", "origin", &format!("candidate:{}", kept(tag))],
        )
        .unwrap();
    for word in ["make", "copy"] {
        f.err(&[word], train(&f, word, tag), "not-clean");
    }
}

#[test]
fn a_train_base_must_be_on_main_and_below_the_tip() {
    let f = Fixture::new();
    let prefix = staged(&f);
    let tip = commit(&f.git, &f.seed, "last", "last", "last");
    f.git
        .run(&f.seed, ["push", "origin", &format!("HEAD:{}", kept(&tip))])
        .unwrap();
    f.git.run(&f.seed, ["checkout", "main"]).unwrap();
    let newer = commit(&f.git, &f.seed, "next", "next", "next");
    f.git.run(&f.seed, ["push", "origin", "main"]).unwrap();
    for (word, key) in [("make", KEY.to_owned()), ("copy", format!("{KEY}=gate"))] {
        for base in [&prefix, &newer] {
            let mut ask = train(&f, word, &tip);
            ask["merge"]["base"] = json!(base);
            f.err(&[word], ask, "not-clean");
        }
        // The published base can be behind the current main.
        f.ok(&[word], train(&f, word, &tip));
        f.free(&key, build());
    }
}

#[test]
fn a_staged_tip_is_only_for_a_builders_gate_merge() {
    let f = Fixture::new();
    let tip = staged(&f);
    for user in [turn("impl"), turn("review"), build()] {
        f.err(
            &["make"],
            json!({"task":task(),"user":user,"at":tip}),
            "not-clean",
        );
    }
    f.err(
        &["make"],
        json!({"kind":"main","repo":"demo","user":build(),"at":tip}),
        "not-clean",
    );
    for purpose in ["test", "debug"] {
        f.err(&["copy"], copy(purpose, &tip), "not-clean");
        let mut replay = train(&f, "copy", &tip);
        replay["purpose"] = purpose.into();
        replay["user"] = turn(purpose);
        replay["from_build"] = ID.into();
        f.err(&["copy"], replay, "not-clean");
    }
    for word in ["make", "copy"] {
        let mut ask = train(&f, word, &tip);
        ask["from_build"] = ID.into();
        f.err(&[word], ask.clone(), "not-clean");
        ask["user"] = turn("test");
        f.err(&[word], ask, "bad-request");
    }
}

#[test]
fn interrupted_train_keeps_only_the_proved_tip_before_and_after_task_json() {
    for recorded in [false, true] {
        for next in ["make", "remove"] {
            let f = Fixture::new();
            let tip = staged(&f);
            // Capture the proof at the fast-forward, before task.json.
            post_merge(
                &f,
                "test ! -e ../task.json && cp ../pushed-head.json ../tmp/at-merge",
            );
            let tree = dir(&f.ok(&["make"], train(&f, "make", &tip)));
            let proof = fs::read(tree.join("tmp/at-merge")).unwrap();
            assert_eq!(serde_json::from_slice::<String>(&proof).unwrap(), tip);
            // Neither stop reached the claim or free.
            fs::remove_file(tree.join("user.json")).unwrap();
            if !recorded {
                fs::remove_file(tree.join("task.json")).unwrap();
            }
            discard(&f, &tip);
            if next == "make" {
                let made = f.ok(&["make"], onto(&f, "make", &f.base));
                assert_eq!(made["reused"], recorded);
                assert!(tree.join("src/topic").exists());
            } else {
                assert_eq!(f.ok(&["remove", KEY], Value::Null)["salvage"], Value::Null);
                assert!(!tree.exists());
            }
        }
    }
}

#[test]
fn interrupted_train_copy_can_be_replaced_after_ref_cleanup() {
    for recorded in [false, true] {
        let f = Fixture::new();
        let tip = staged(&f);
        let tree = dir(&f.ok(&["copy"], train(&f, "copy", &tip)));
        fs::remove_file(tree.join("user.json")).unwrap();
        if !recorded {
            fs::remove_file(tree.join("task.json")).unwrap();
        }
        discard(&f, &tip);
        assert_eq!(f.ok(&["copy"], f.gate())["reused"], recorded);
        assert!(tree.join("src/topic").exists());
    }
}

#[test]
fn a_dirty_train_cannot_be_claimed_by_make() {
    dirty_train("make", "demo-12");
}

#[test]
fn a_dirty_train_cannot_be_claimed_by_copy() {
    dirty_train("copy", "demo-12-gate");
}

fn dirty_train(word: &str, name: &str) {
    let f = Fixture::new();
    let tip = staged(&f);
    post_merge(&f, "echo changed > ahead");
    f.err(&[word], train(&f, word, &tip), "not-clean");
    let tree = f.root.join("work/.tasks/demo-12").join(name);
    assert!(!tree.join("user.json").exists());
    assert_eq!(f.head(&tree), tip);
    assert_eq!(
        fs::read_to_string(tree.join("src/ahead")).unwrap(),
        "changed\n"
    );
}

#[test]
fn a_hook_that_moves_the_train_checkout_cannot_claim_the_proof() {
    let f = Fixture::new();
    let tip = staged(&f);
    post_merge(
        &f,
        "echo keep > private && git add private && git -c user.name=t -c user.email=t@example.invalid commit -qm private",
    );
    f.err(&["make"], train(&f, "make", &tip), "not-clean");
    f.err(&["remove", KEY], Value::Null, "not-on-forge");
    assert!(
        f.root
            .join("work/.tasks/demo-12/demo-12/src/private")
            .is_file()
    );
}

#[test]
fn a_private_commit_above_a_train_tip_survives_reuse_and_removal() {
    let f = Fixture::new();
    let tip = staged(&f);
    let tree = dir(&f.ok(&["make"], train(&f, "make", &tip)));
    discard(&f, &tip);
    let mine = commit(&f.git, &tree.join("src"), "private", "keep", "private");
    f.free(KEY, build());
    f.err(&["make"], onto(&f, "make", &f.base), "not-clean");
    f.err(&["remove", KEY], Value::Null, "not-on-forge");
    assert_eq!(f.head(&tree), mine);
}
