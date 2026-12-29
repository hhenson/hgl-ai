use super::*;

#[test]
fn follow_check_preserves_refs_index_and_worktree_across_interrupted_attempts() {
    let f = Fixture::new();
    f.host_file("[tree]\nhost = 'local'\n");
    let local = |args: &[&str]| f.git.run(&f.src, args).unwrap();
    let remote = |args: &[&str]| f.git.run(&f.forge, args).unwrap();
    let head = f.head();
    let tree = local(&["rev-parse", "HEAD^{tree}"]).trim().to_owned();
    let main = local(&["commit-tree", &tree, "-p", &head, "-m", "main"])
        .trim()
        .to_owned();
    local(&["push", "-q", "origin", &format!("{main}:refs/heads/main")]);
    local(&["push", "-q", "origin", "HEAD:refs/heads/q12-fix"]);

    // Produce commits outside the task repository so the check must fetch.
    let producer = f.root.join("producer");
    f.git
        .run(
            &f.root,
            [
                "clone",
                "-q",
                f.forge.to_str().unwrap(),
                producer.to_str().unwrap(),
            ],
        )
        .unwrap();
    let produce = |args: &[&str]| f.git.run(&producer, args).unwrap().trim().to_owned();
    let commit = |parents: &[&str], message: &str| {
        let mut args = vec!["commit-tree", &tree];
        for parent in parents {
            args.extend(["-p", parent]);
        }
        args.extend(["-m", message]);
        produce(&args)
    };
    let attempt = commit(&[&head, &main], "follow attempt");
    let later = commit(&[&attempt], "later work");
    let other = commit(&[&head], "unrelated work");
    let author = commit(&[&head, &main], "author merge");
    let move_remote = |tip: &str| {
        produce(&[
            "push",
            "-q",
            "--force",
            "origin",
            &format!("{tip}:refs/heads/q12-fix"),
        ]);
    };

    // Tree may return the checkout itself. Before Roles opens it, the sibling
    // journal directory does not exist.
    let listed = |life| {
        let row = json!({
            "host":"local", "key":"local=demo=12", "kind":"task",
            "task":{"repo":"demo","issue":12}, "path":f.src, "branch":"q12-fix",
            "created_at":"created", "life":life
        });
        fs::write(f.root.join("list-answer"), json!([row]).to_string()).unwrap();
    };
    listed(0);
    let journal = f.src.with_file_name("src.roles");
    let request = json!({"repo":"demo","issue":12,"pr":40,"head":head,"main":main});

    fs::write(f.src.join("file"), "staged\n").unwrap();
    local(&["add", "file"]);
    fs::write(f.src.join("file"), "unstaged\n").unwrap();
    fs::write(f.src.join("untracked"), "untracked\n").unwrap();
    fs::write(f.src.join(".git/FETCH_HEAD"), "existing fetch head\n").unwrap();
    local(&["config", "fetch.prune", "true"]);
    let snapshot = || {
        (
            local(&["for-each-ref"]),
            remote(&["for-each-ref"]),
            [
                "file",
                "untracked",
                ".git/HEAD",
                ".git/index",
                ".git/FETCH_HEAD",
            ]
            .map(|path| fs::read(f.src.join(path)).unwrap()),
            fs::read(journal.join("work.json")).ok(),
        )
    };
    let check_outcome = |expected: Option<(&str, &str)>| {
        let before = snapshot();
        let output = f.role_command("follow-check", &request).output().unwrap();
        let actual: Value = serde_json::from_slice(&output.stdout).unwrap();
        if let Some((outcome, head)) = expected {
            assert_eq!(output.status.code(), Some(0), "{output:?}");
            assert_eq!(actual, json!({"outcome":outcome,"head":head}));
        } else {
            assert_eq!(output.status.code(), Some(1), "{output:?}");
            assert!(actual["error"].is_string(), "{actual}");
        }
        assert_eq!(snapshot(), before);
        actual
    };

    check_outcome(Some(("not_pushed", &head)));
    assert!(!journal.exists());
    fs::create_dir(&journal).unwrap();
    let write_attempt = |merge: &str| {
        let work = json!({"follow":{"offer":request,"branch":"q12-fix","merge":merge}});
        fs::write(journal.join("work.json"), work.to_string()).unwrap();
    };
    write_attempt(&attempt);
    check_outcome(Some(("not_pushed", &head)));
    move_remote(&attempt);
    check_outcome(Some(("pushed", &attempt)));
    move_remote(&later);
    check_outcome(Some(("pushed", &attempt)));
    move_remote(&other);
    check_outcome(Some(("not_pushed", &other)));
    move_remote(&author);
    check_outcome(Some(("not_pushed", &author)));

    // A replacement may have lost the earlier attempt's journal, or may
    // have recorded a later attempt using the same target.
    let marker_dir = f.root.join("state/hgl-ai/roles/local=demo=12.follow");
    fs::create_dir_all(&marker_dir).unwrap();
    let marker = json!({"branch":"q12-fix","path":f.src,"life":0,"created_at":"created"});
    fs::write(
        marker_dir.join(format!("40-{head}-{main}.json")),
        marker.to_string(),
    )
    .unwrap();
    listed(12);
    check_outcome(None);
    fs::remove_file(journal.join("work.json")).unwrap();
    check_outcome(None);
    move_remote(&other);
    check_outcome(Some(("not_pushed", &other)));
    write_attempt(&attempt);
    move_remote(&later);
    check_outcome(Some(("pushed", &attempt)));

    let lock = fs::File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(journal.join("work.lock"))
        .unwrap();
    lock.try_lock().unwrap();
    let rejected = check_outcome(None);
    assert!(
        rejected["error"]
            .as_str()
            .unwrap()
            .contains("work lock is held")
    );
    drop(lock);

    // Tree still reports the original life, but its sibling journal is gone.
    listed(0);
    fs::remove_dir_all(&journal).unwrap();
    check_outcome(None);
    move_remote(&other);
    check_outcome(Some(("not_pushed", &other)));
}
