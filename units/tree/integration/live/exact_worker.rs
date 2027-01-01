//! Writable reassignment on a host with its own clone.
use super::*;

const SECOND_KEY: &str = "host-b=demo=12";

fn second_host(f: &Fixture) {
    fs::write(
        f.root.join("host.toml"),
        format!(
            "[tree]\nhost='host-b'\nwork_root='{0}/second'\nclone_url='file://{0}/{{repo}}.git'\n",
            f.root.display()
        ),
    )
    .unwrap();
}

fn exact(branch: &str, head: &str) -> Value {
    let mut ask = make();
    ask["create"]["branch"] = branch.into();
    ask["create"]["head"] = head.into();
    ask
}

fn at(f: &Fixture, made: &Value, branch: &str, head: &str) -> PathBuf {
    let tree = dir(made);
    assert_eq!(made["key"], SECOND_KEY);
    assert_eq!(made["file"]["branch"], branch);
    assert_eq!(made["file"]["review"], false);
    assert_eq!(f.head(&tree), head);
    let on = f
        .git
        .run(&tree.join("src"), ["symbolic-ref", "HEAD"])
        .unwrap();
    assert_eq!(on.trim(), format!("refs/heads/{branch}"));
    tree
}

fn verify(head: &str) -> Value {
    json!({"repo": "demo", "head": head})
}

#[test]
fn verify_head_fetches_a_commit_served_only_by_id_without_making_a_tree() {
    let f = Fixture::new();
    f.delete_topic();
    f.git
        .run(
            &f.root.join("demo.git"),
            ["config", "uploadpack.allowAnySHA1InWant", "true"],
        )
        .unwrap();
    second_host(&f);

    let request = verify(&f.head);
    let path = f.root.join("verify-head.json");
    fs::write(&path, request.to_string()).unwrap();
    let foreign_objects = f.root.join("foreign-objects");
    fs::create_dir(&foreign_objects).unwrap();
    let output = f
        .command(&["verify-head", "--request", path.to_str().unwrap()])
        .env("GIT_OBJECT_DIRECTORY", &foreign_objects)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        request
    );

    let work = f.root.join("second");
    assert!(fs::read_dir(&foreign_objects).unwrap().next().is_none());
    assert!(!work.join(".tasks").exists());
    assert!(!work.join(".main").exists());
    assert_eq!(f.ok(&["list", "--no-size"], Value::Null), json!([]));
    assert_eq!(
        f.git
            .run(&work.join("clones/demo"), ["cat-file", "-t", &f.head])
            .unwrap()
            .trim(),
        "commit"
    );
}

#[test]
fn verify_head_refuses_missing_and_local_only_commits_without_changing_a_tree() {
    let f = Fixture::new();
    let tree = f.topic();
    let src = tree.join("src");
    let local = commit(&f.git, &src, "mine", "mine", "mine");
    let claim = fs::read(tree.join("user.json")).unwrap();
    let task = fs::read(tree.join("task.json")).unwrap();
    fs::write(src.join("edit"), "keep").unwrap();

    let cmd = ["verify-head"];
    f.err(&cmd, verify(&"1".repeat(40)), "not-on-forge");
    f.err(&cmd, verify(&local), "not-on-forge");
    f.err(&cmd, verify("0123"), "bad-request");
    assert_eq!(f.ok(&cmd, verify(&f.head)), verify(&f.head));
    f.disconnect();
    f.err(&cmd, verify(&f.head), "not-clean");

    assert_eq!(f.head(&tree), local);
    assert_eq!(fs::read(tree.join("user.json")).unwrap(), claim);
    assert_eq!(fs::read(tree.join("task.json")).unwrap(), task);
    assert_eq!(fs::read_to_string(src.join("edit")).unwrap(), "keep");
}

#[test]
fn verify_head_refuses_an_annotated_tag_object() {
    let f = Fixture::new();
    let mut args = testing::IDENTITY.to_vec();
    args.extend(["tag", "-a", "v1", "-m", "tag", &f.base]);
    f.git.run(&f.seed, args).unwrap();
    f.git.run(&f.seed, ["push", "origin", "v1"]).unwrap();
    let tag = f.git.run(&f.seed, ["rev-parse", "v1"]).unwrap();
    f.err(&["verify-head"], verify(tag.trim()), "not-on-forge");
}

#[test]
fn exact_worker_starts_from_old_main_without_a_task_push() {
    let f = Fixture::new();
    f.ok(&["make"], make());
    commit(&f.git, &f.seed, "next", "next", "next");
    f.git.run(&f.seed, ["push", "origin", "main"]).unwrap();
    second_host(&f);

    let mut ask = exact("q12-fix", &f.base);
    ask["create"]["base"] = "main".into();
    let made = f.ok(&["make"], ask);
    at(&f, &made, "q12-fix", &f.base);
    assert_eq!(made["file"]["start"], f.base);
}

/// hgl-ai#7381: the note of a failed turn gave the new place its branch name.
#[test]
fn a_moved_task_needs_its_branch_named_whatever_the_forge_has_at_its_head() {
    let f = Fixture::new();
    f.topic();
    second_host(&f);
    let unnamed = |head: &str| {
        let mut ask = exact("topic", head);
        ask["create"].as_object_mut().unwrap().remove("branch");
        ask["create"]["title"] = "a turn of yours failed, put this right".into();
        ask["create"]["refuse_unknown_branch"] = true.into();
        ask
    };
    let refused = |ask| {
        f.err(&["make"], ask, "branch-unknown");
        assert!(!f.root.join("second/.tasks/demo-12/demo-12/src").exists());
    };
    // The task's own branch is alone at the head, which no one can tell from here.
    refused(unnamed(&f.head));
    // Its branch went on, and only another ref stays at the head.
    f.git
        .run(&f.seed, ["push", "origin", "topic:refs/heads/backup"])
        .unwrap();
    f.git.run(&f.seed, ["checkout", "topic"]).unwrap();
    commit(&f.git, &f.seed, "newer", "newer", "newer");
    f.git.run(&f.seed, ["push", "origin", "topic"]).unwrap();
    refused(unnamed(&f.head));
    // Its branch stands at a commit of main.
    f.git
        .run(&f.seed, ["push", "origin", "main:refs/heads/early"])
        .unwrap();
    refused(unnamed(&f.base));
    // Nor is a name made up where the request has no head.
    let mut headless = unnamed(&f.base);
    headless["create"].as_object_mut().unwrap().remove("head");
    refused(headless);
    let mut bad = unnamed(&f.head);
    bad["create"]["refuse_unknown_branch"] = "yes".into();
    f.err(&["make"], bad, "bad-request");

    at(
        &f,
        &f.ok(&["make"], exact("topic", &f.head)),
        "topic",
        &f.head,
    );
    f.free(SECOND_KEY, turn("impl"));
    // The place stands, and its record names the branch.
    at(&f, &f.ok(&["make"], unnamed(&f.head)), "topic", &f.head);
}

/// Every file below `dir` with its bytes, and every directory.
fn files(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).into_iter().flatten() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(files(&path));
            found.push((path, Vec::new()));
        } else {
            let bytes = fs::read(&path).unwrap();
            found.push((path, bytes));
        }
    }
    found.sort();
    found
}

/// The refusal comes before the later life is recorded: the earlier one still gets in.
#[test]
fn an_unknown_branch_is_refused_before_a_later_life_or_a_gates_merge_changes_the_place() {
    let f = Fixture::new();
    f.topic();
    second_host(&f);
    let places = f.root.join("second/.tasks");
    let of = |life: u64| {
        let mut ask = make();
        ask["create"]["refuse_unknown_branch"] = true.into();
        ask["life"] = life.into();
        ask
    };
    let refused = |ask: Value, code: &str| {
        let before = files(&places);
        f.err(&["make"], ask, code);
        assert_eq!(files(&places), before);
    };
    let mut merge = make();
    merge["user"] = build();
    merge["merge"] = json!({"head": f.head, "base": f.base});
    merge["create"]["refuse_unknown_branch"] = true.into();
    refused(of(70), "branch-unknown");
    refused(merge.clone(), "branch-unknown");

    // The reader's tree names no branch, and a request of the first life still gets it.
    let reader = json!({"task": task(), "user": turn("review"), "at": f.base});
    f.ok(&["make"], reader.clone());
    refused(of(70), "in-use");
    f.free(SECOND_KEY, turn("review"));
    refused(of(70), "branch-unknown");
    refused(merge.clone(), "branch-unknown");
    f.ok(&["make"], reader);
    f.free(SECOND_KEY, turn("review"));

    // Nor is a removed place opened, and a late request is still told that it is removed.
    f.ok(&["remove", SECOND_KEY], Value::Null);
    refused(of(70), "branch-unknown");
    let mut late = of(70);
    late.as_object_mut().unwrap().remove("life");
    refused(late, "removed");

    // With the branch named the later life is let in, and then it is on record.
    let mut named = of(70);
    named["create"]["branch"] = "topic".into();
    at(&f, &f.ok(&["make"], named), "topic", &f.head);
    f.free(SECOND_KEY, turn("impl"));
    // The build gets past the refusal, to the rule that a writer's tree is not moved.
    f.err(&["make"], merge, "not-at-head");
    at(&f, &f.ok(&["make"], of(71)), "topic", &f.head);
}

/// A free that stopped left its record pending. The refusal neither finishes nor drops it, and
/// the next request that is let in does.
#[test]
fn an_unknown_branch_is_refused_before_a_stopped_release_is_settled() {
    let f = Fixture::new();
    f.topic();
    second_host(&f);
    let (places, salvage) = (f.root.join("second/.tasks"), f.root.join("second/salvage"));
    let released = places.join("demo-12/released");
    let pending = released.join("1.pending");
    let refused = |ask: &Value, code: &str| {
        let before = (files(&places), files(&salvage));
        f.err(&["make"], ask.clone(), code);
        assert_eq!((files(&places), files(&salvage)), before);
    };
    let unnamed = |user: &Value, life: Option<u64>| {
        let mut ask = make();
        ask["user"] = user.clone();
        ask["create"]["refuse_unknown_branch"] = true.into();
        if let Some(life) = life {
            ask["life"] = life.into();
        }
        ask
    };
    let pend = |of: Value| {
        let mut record = json!({"way":"release","key":SECOND_KEY,"reason":"x",
            "released_at":"20261219T110000Z"});
        for (name, value) in of.as_object().unwrap() {
            record[name] = value.clone();
        }
        fs::create_dir_all(&released).unwrap();
        fs::write(&pending, record.to_string()).unwrap();
    };
    let writer = turn("impl");
    let at_base = |user: &Value| json!({"task": task(), "user": user, "at": f.base});
    let reader = turn("review");
    let of_reader = json!({"at": reader["turn"], "user": reader});

    // The reader still has the tree, and then its claim is gone.
    f.ok(&["make"], at_base(&reader));
    pend(of_reader.clone());
    for life in [None, Some(70)] {
        refused(&unnamed(&writer, life), "in-use");
    }
    fs::remove_file(places.join("demo-12/demo-12/user.json")).unwrap();
    for life in [None, Some(70)] {
        refused(&unnamed(&writer, life), "branch-unknown");
    }
    // A record that cannot be trusted is still the first thing told.
    fs::write(&pending, "{").unwrap();
    refused(&unnamed(&writer, Some(70)), "user-unknown");
    pend(of_reader);

    // A build is let in, which finishes the record. It asks again while it has the tree.
    f.ok(&["make"], at_base(&build()));
    assert!(!pending.exists() && released.join("1.json").is_file());
    fs::remove_file(released.join("1.json")).unwrap();
    pend(json!({"at": build()["build"], "user": build()}));
    for life in [None, Some(70)] {
        refused(&unnamed(&build(), life), "branch-unknown");
    }
    f.ok(&["make"], at_base(&build()));
    assert!(!pending.exists() && !released.join("1.json").exists());
    f.free(SECOND_KEY, build());

    // Nor does the empty directory go to which an unreadable claim was to be moved.
    let kept = salvage.join("user-demo-12-x");
    fs::create_dir_all(&kept).unwrap();
    pend(json!({"at": "unreadable", "kept": kept.join("user.json")}));
    refused(&unnamed(&writer, Some(70)), "branch-unknown");
    f.ok(&["make"], at_base(&build()));
    assert!(!pending.exists() && !kept.exists());
}

/// The journal alone says that the place had no branch, and the removal waits for a request
/// that is let in.
#[test]
fn an_unknown_branch_is_refused_before_a_removal_that_stopped_is_finished() {
    let f = Fixture::new();
    f.topic();
    second_host(&f);
    let places = f.root.join("second/.tasks");
    let retired = places.join(".retired-demo-12");
    fs::create_dir_all(retired.join("demo-12/tmp")).unwrap();
    let journal = json!({"result":{"key":SECOND_KEY,"salvage":null},"old":null,"life":7,
        "unknown":false,"saved":[],"files":[],"disposal":"delete"});
    fs::write(retired.join(".removal.json"), journal.to_string()).unwrap();
    let mut ask = make();
    ask["create"]["refuse_unknown_branch"] = true.into();
    ask["life"] = 70.into();
    let before = files(&places);
    f.err(&["make"], ask.clone(), "branch-unknown");
    assert_eq!(files(&places), before);

    ask["create"]["branch"] = "topic".into();
    at(&f, &f.ok(&["make"], ask), "topic", &f.head);
    assert!(!retired.exists());
}

/// The caller that does not ask for the refusal gets a name from the title, as before.
#[test]
fn a_moved_task_gets_a_name_from_the_title_unless_the_refusal_is_asked_for() {
    for asked in [None, Some(false)] {
        let f = Fixture::new();
        f.topic();
        second_host(&f);
        let mut ask = exact("topic", &f.head);
        ask["create"].as_object_mut().unwrap().remove("branch");
        if let Some(asked) = asked {
            ask["create"]["refuse_unknown_branch"] = asked.into();
        }
        at(&f, &f.ok(&["make"], ask), "q12-fix", &f.head);
    }
}

/// The name on the forge depends on the host that began the task.
#[test]
fn a_moved_task_keeps_its_named_branch_in_each_form() {
    for branch in ["q12-assign", "v3/q12-assign", "v3/q12-task"] {
        let f = Fixture::new();
        f.topic();
        f.git
            .run(
                &f.seed,
                ["push", "origin", &format!("{}:refs/heads/{branch}", f.head)],
            )
            .unwrap();
        second_host(&f);
        let mut ask = exact(branch, &f.head);
        ask["create"]["title"] = "a turn of yours failed, put this right".into();
        ask["create"]["refuse_unknown_branch"] = true.into();
        at(&f, &f.ok(&["make"], ask), branch, &f.head);
    }
}

#[test]
fn exact_worker_ignores_a_newer_branch_tip_on_creation_and_reuse() {
    let f = Fixture::new();
    f.topic();
    f.git.run(&f.seed, ["checkout", "topic"]).unwrap();
    let newer = commit(&f.git, &f.seed, "newer", "newer", "newer");
    f.git.run(&f.seed, ["push", "origin", "topic"]).unwrap();
    second_host(&f);

    let ask = exact("topic", &f.head);
    let tree = at(&f, &f.ok(&["make"], ask.clone()), "topic", &f.head);
    let lock = f
        .git
        .run(
            &tree.join("src"),
            [
                "rev-parse",
                "--path-format=absolute",
                "--git-path",
                "index.lock",
            ],
        )
        .unwrap();
    let lock = Path::new(lock.trim());
    drop(old_lock(lock));
    let moved = f.ok(&["make"], exact("topic", &newer));
    assert!(!lock.exists());
    assert_eq!(moved["reused"], true);
    assert_eq!(moved["file"]["start"], f.head);
    at(&f, &moved, "topic", &newer);
    f.free(SECOND_KEY, turn("impl"));

    let src = tree.join("src");
    f.git.run(&src, ["checkout", "--detach", &f.base]).unwrap();
    let reused = f.ok(&["make"], ask.clone());
    assert_eq!(reused["reused"], true);
    assert_eq!(reused["file"]["start"], f.head);
    at(&f, &reused, "topic", &f.head);
    f.free(SECOND_KEY, turn("impl"));

    let local = commit(&f.git, &src, "mine", "mine", "mine");
    f.err(&["make"], ask.clone(), "not-clean");
    assert_eq!(f.head(&tree), local);
    f.git.run(&src, ["checkout", "--detach", &newer]).unwrap();
    f.err(&["make"], ask, "not-clean");
    assert_eq!(f.head(&tree), newer);
    assert_eq!(
        f.git
            .run(&src, ["rev-parse", "refs/heads/topic"])
            .unwrap()
            .trim(),
        local
    );
}

#[test]
fn exact_worker_fetches_a_deleted_branch_commit_by_id() {
    let f = Fixture::new();
    f.topic();
    f.delete_topic();
    f.git
        .run(
            &f.root.join("demo.git"),
            ["config", "uploadpack.allowAnySHA1InWant", "true"],
        )
        .unwrap();
    second_host(&f);

    let made = f.ok(&["make"], exact("topic", &f.head));
    at(&f, &made, "topic", &f.head);
    assert_eq!(made["file"]["start"], f.head);
}

#[test]
fn exact_worker_refuses_a_local_only_commit_even_with_the_object_in_its_clone() {
    let f = Fixture::new();
    let first = f.topic();
    let src = first.join("src");
    let local = commit(&f.git, &src, "mine", "mine", "mine");
    second_host(&f);

    let main = f.ok(
        &["make"],
        json!({"kind":"main","repo":"demo","user":build()}),
    );
    let clone = f.root.join("second/clones/demo");
    f.git
        .run(&clone, ["fetch", src.to_str().unwrap(), &local])
        .unwrap();
    f.err(&["make"], exact("topic", &local), "not-clean");
    assert!(!dir(&main).join("src/mine").exists());
    assert_eq!(f.head(&first), local);

    let made = f.ok(&["make"], exact("topic", &f.head));
    at(&f, &made, "topic", &f.head);
}

#[test]
fn exact_worker_cannot_take_an_owed_claim() {
    let f = Fixture::new();
    second_host(&f);
    let tree = at(
        &f,
        &f.ok(&["make"], exact("topic", &f.head)),
        "topic",
        &f.head,
    );
    let mut next = exact("topic", &f.base);
    next["user"]["turn"] = "20261219T110000Z-impl".into();
    f.err(&["make"], next.clone(), "in-use");
    next["recover"] = json!({"turn":turn("impl")["turn"]});
    f.err(&["make"], next, "bad-request");
    assert_eq!(f.head(&tree), f.head);
}

#[test]
fn exact_worker_keeps_hook_edits_without_claiming_the_checkout() {
    use std::os::unix::fs::PermissionsExt;

    for (convert, stage) in [(false, false), (false, true), (true, false)] {
        let f = Fixture::new();
        second_host(&f);
        if convert {
            f.ok(
                &["make"],
                json!({"task": task(), "user": turn("review"), "at": f.base}),
            );
            f.free(SECOND_KEY, turn("review"));
        } else {
            f.ok(
                &["make"],
                json!({"kind":"main","repo":"demo","user":build()}),
            );
        }

        let hooks = f.root.join("second/clones/demo/hooks");
        let hook = hooks.join("post-checkout");
        let edit = "printf '%s\n' edited > topic";
        let stage = if stage { "git add -- topic" } else { "" };
        fs::write(&hook, format!("#!/bin/sh\n{edit}\n{stage}\n")).unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();

        let ask = exact("topic", &f.head);
        f.err(&["make"], ask.clone(), "not-clean");
        let tree = f.root.join("second/.tasks/demo-12/demo-12");
        let src = tree.join("src");
        assert_eq!(f.head(&tree), f.head);
        assert_eq!(fs::read_to_string(src.join("topic")).unwrap(), "edited\n");
        assert!(!tree.join("user.json").exists());

        fs::remove_file(hook).unwrap();
        f.git
            .run(
                &src,
                [
                    "restore",
                    "--source=HEAD",
                    "--staged",
                    "--worktree",
                    "--",
                    "topic",
                ],
            )
            .unwrap();
        let made = f.ok(&["make"], ask);
        assert_eq!(made["reused"], true);
        assert_eq!(made["file"]["start"], f.head);
        at(&f, &made, "topic", &f.head);
    }
}
