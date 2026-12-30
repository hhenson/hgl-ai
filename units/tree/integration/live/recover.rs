//! The recovery form of `make` (hgl-ai#3088): a turn that first does the round end that an
//! earlier turn of its seat owes takes the tree over that turn's claim.
use super::*;

#[test]
fn a_fresh_host_starts_at_the_confirmed_commit_even_after_main_advances() {
    let f = Fixture::new();
    let a = f.topic();
    let src = a.join("src");
    let head = commit(&f.git, &src, "from-a", "work", "work");
    f.git.run(&src, ["push", "origin", "topic"]).unwrap();
    f.free(KEY, turn("impl"));
    let main = commit(&f.git, &f.seed, "new-main", "later", "later");
    f.git.run(&f.seed, ["push", "origin", "main"]).unwrap();

    // Same authorized repository, independent clone and task directory.
    let config = f.root.join("host.toml");
    let second = fs::read_to_string(&config)
        .unwrap()
        .replace("host-a", "host-b")
        .replace("/work'", "/second'");
    fs::write(config, second).unwrap();
    let mut ask = make();
    ask["user"] = next();
    let missing = "a".repeat(40);
    ask["create"]["head"] = json!(missing);
    let (code, refused) = f.call(&["make"], ask.clone());
    assert_eq!(code, 1, "{refused}");
    assert_eq!(refused["code"], "not-at-head");
    assert!(refused["error"].as_str().unwrap().contains(&missing));

    // The generated branch is absent. The previous host pushed to topic.
    ask["create"]["head"] = json!(head);
    let made = f.ok(&["make"], ask.clone());
    assert_eq!(made["reused"], false);
    assert_eq!(made["file"]["start"], head);
    assert_eq!(f.head(&dir(&made)), head);
    assert_ne!(head, main);

    // An existing checkout with unpaid work cannot be reset by a pin.
    let b = dir(&made);
    let local = commit(&f.git, &b.join("src"), "local", "unpaid", "unpaid");
    f.err(&["make"], ask.clone(), "not-at-head");
    // Local availability alone cannot prove that the task's origin has it.
    ask["create"]["head"] = json!(local);
    f.err(&["make"], ask, "not-at-head");
    assert_eq!(f.head(&b), local);

    let mut first = make();
    first["task"]["issue"] = json!(13);
    first["user"]["seat"]["issue"] = json!(13);
    let fresh = f.ok(&["make"], first);
    assert_eq!(f.head(&dir(&fresh)), main);
}

/// The turn after the one that `make()` and `Fixture::topic` name.
fn next() -> Value {
    let mut user = turn("impl");
    user["turn"] = "20261219T114500Z-impl".into();
    user
}

/// The next turn asks for the tree of branch topic, and owes the round end of the first.
fn recovery() -> Value {
    let mut ask = make();
    ask["create"]["branch"] = "topic".into();
    ask["user"] = next();
    ask["recover"] = json!({"turn":turn("impl")["turn"]});
    ask
}

fn without(mut ask: Value) -> Value {
    ask.as_object_mut().unwrap().remove("recover");
    ask
}

/// The same turn for a verdict on the pull request at `head`.
fn verdict(head: &str) -> Value {
    let mut ask = recovery();
    ask["create"] = json!({"kind":"pull-request","branch":"topic","verdict_heads":[head]});
    ask
}

/// Another host pushes a change of `file` to topic.
fn advance(f: &Fixture, file: &str) -> String {
    f.git.run(&f.seed, ["checkout", "topic"]).unwrap();
    let head = commit(&f.git, &f.seed, file, "pushed", "pushed");
    f.git.run(&f.seed, ["push", "origin", "topic"]).unwrap();
    head
}

fn status(f: &Fixture, src: &Path) -> String {
    let args = ["status", "--porcelain", "--branch", "--untracked-files=all"];
    f.git.run(src, args).unwrap()
}

/// `ask` is refused without the recovery form. With it the turn has the tree, whose
/// checkout and record are as they were. The result's `refresh`.
fn blocked(f: &Fixture, tree: &Path, ask: Value) -> Value {
    let src = tree.join("src");
    let look = || {
        let on = f.git.output(&src, ["symbolic-ref", "HEAD"]).unwrap().stdout;
        let record = fs::read(tree.join("task.json")).unwrap();
        (f.head(tree), on, status(f, &src), record)
    };
    // The first look follows a fetch, which counts in the status of the branch.
    f.git.run(&src, ["fetch", "--quiet", "origin"]).unwrap();
    let before = look();
    let mut same = without(ask.clone());
    same["user"] = turn("impl");
    f.err(&["make"], same, "not-clean");

    // A retry gets the same answer.
    let mut answers = Vec::new();
    for _ in 0..2 {
        let made = f.ok(&["make"], ask.clone());
        assert_eq!(made["reused"], true);
        assert_eq!(dir(&made), tree);
        assert_eq!(f.ok(&["list"], Value::Null)[0]["user"], ask["user"]);
        assert_eq!(look(), before);
        answers.push(made["refresh"].clone());
    }
    assert_eq!(answers[0], answers[1]);
    answers.remove(0)
}

#[test]
fn a_recovery_replaces_only_the_claim_of_the_owed_turn() {
    let f = Fixture::new();
    let tree = f.topic();
    f.err(&["make"], without(recovery()), "in-use");
    let mut another = recovery();
    another["recover"]["turn"] = "20261219T093000Z-impl".into();
    f.err(&["make"], another, "in-use");
    // The owed id under another seat.
    let mut seat = recovery();
    seat["user"]["seat"]["role"] = "debug".into();
    f.err(&["make"], seat, "in-use");
    assert_eq!(f.ok(&["list"], Value::Null)[0]["user"], turn("impl"));

    let head = advance(&f, "later");
    let made = f.ok(&["make"], recovery());
    assert_eq!(dir(&made), tree);
    assert_eq!(made["reused"], true);
    assert!(made.get("refresh").is_none(), "{made}");
    assert_eq!(f.head(&tree), head);
    assert_eq!(f.ok(&["list"], Value::Null)[0]["user"], next());
    // The answer was lost.
    assert_eq!(f.ok(&["make"], recovery())["reused"], true);
    // The owed turn has nothing here any more.
    f.err(&["make"], make(), "in-use");
    f.err(&["free"], json!({"key":KEY,"user":turn("impl")}), "in-use");
    assert_eq!(f.free(KEY, next()), true);

    f.ok(&["make"], json!({"task":task(),"user":build(),"at":head}));
    f.err(&["make"], recovery(), "in-use");
    f.free(KEY, build());
    f.ok(
        &["make"],
        json!({"task":task(),"user":turn("review"),"at":head}),
    );
    f.err(&["make"], recovery(), "in-use");
}

#[test]
fn a_recovery_makes_a_tree_where_there_is_none() {
    let f = Fixture::new();
    let made = f.ok(&["make"], recovery());
    assert_eq!(made["reused"], false);
    assert!(made.get("refresh").is_none(), "{made}");
    assert_eq!(f.free(KEY, next()), true);
}

/// The issue was closed and opened again while the owed turn had the tree.
#[test]
fn a_recovery_in_a_later_life_takes_the_claim() {
    let f = Fixture::new();
    f.topic();
    let mut ask = recovery();
    ask["life"] = 70.into();
    f.err(&["make"], without(ask.clone()), "in-use");
    f.ok(&["make"], ask);
    assert_eq!(f.ok(&["list"], Value::Null)[0]["user"], next());
    f.err(&["make"], recovery(), "removed");
}

#[test]
fn a_diverged_branch_comes_back_as_a_result() {
    for pr in [false, true] {
        let f = Fixture::new();
        let tree = f.topic();
        commit(&f.git, &tree.join("src"), "topic", "own", "own");
        let pushed = advance(&f, "topic");
        let ask = if pr { verdict(&pushed) } else { recovery() };
        let refresh = blocked(&f, &tree, ask);
        let why = refresh["blocked"].as_str().unwrap();
        assert!(
            why.contains("branch topic has diverged from origin/topic"),
            "{why}"
        );
        assert_eq!(refresh["files"], json!(["topic"]));
    }
}

#[test]
fn uncommitted_edits_come_back_as_a_result() {
    for pr in [false, true] {
        let f = Fixture::new();
        let tree = f.topic();
        let edit = tree.join("src/topic");
        fs::write(&edit, "edit").unwrap();
        fs::write(tree.join("src/draft"), "draft").unwrap();
        let pushed = advance(&f, "topic");
        let ask = if pr { verdict(&pushed) } else { recovery() };
        let refresh = blocked(&f, &tree, ask);
        let why = refresh["blocked"].as_str().unwrap();
        assert!(why.contains("uncommitted changes"), "{why}");
        // The draft is in no one's way.
        assert_eq!(refresh["files"], json!(["topic"]));
        assert_eq!(fs::read_to_string(edit).unwrap(), "edit");
    }
}

/// The owed turn, or the start of its bridge, freed the tree with its work in it.
#[test]
fn a_tree_that_the_owed_turn_freed_is_taken_as_it_is() {
    let f = Fixture::new();
    let tree = f.topic();
    commit(&f.git, &tree.join("src"), "topic", "own", "own");
    let own = f.head(&tree);
    advance(&f, "topic");
    assert_eq!(f.free(KEY, turn("impl")), true);
    f.err(&["make"], without(recovery()), "not-clean");
    assert!(f.ok(&["list"], Value::Null)[0].get("user").is_none());
    let made = f.ok(&["make"], recovery());
    assert_eq!(made["refresh"]["files"], json!(["topic"]));
    assert_eq!(f.head(&tree), own);
    assert_eq!(f.ok(&["list"], Value::Null)[0]["user"], next());
}

#[test]
fn a_head_on_another_branch_comes_back_as_a_result() {
    let f = Fixture::new();
    let tree = f.topic();
    f.git
        .run(&tree.join("src"), ["checkout", "-b", "try-2"])
        .unwrap();
    let refresh = blocked(&f, &tree, recovery());
    let why = "HEAD is on branch try-2, not the tree's own topic";
    assert_eq!(refresh, json!({"blocked":why,"files":[]}));
}

#[test]
fn another_requested_branch_comes_back_as_a_result() {
    let f = Fixture::new();
    let tree = f.topic();
    let mut ask = recovery();
    ask["create"]["branch"] = "other".into();
    let refresh = blocked(&f, &tree, ask);
    let why = "requested branch other is not the tree's own";
    assert_eq!(refresh, json!({"blocked":why,"files":[]}));
}

/// The owed turn stopped in a merge.
fn begin_merge(f: &Fixture, src: &Path) {
    let mut merge = testing::IDENTITY.to_vec();
    merge.extend(["merge", "--no-commit", "--no-ff", "origin/main"]);
    f.git.run(src, merge).unwrap();
}

/// `ask` fails with `code`, and the tree is still the owed turn's.
fn still_owed(f: &Fixture, ask: Value, code: &str) {
    f.err(&["make"], ask, code);
    assert_eq!(f.ok(&["list"], Value::Null)[0]["user"], turn("impl"));
}

/// Git refuses to move such a checkout.
#[test]
fn a_merge_that_has_not_ended_comes_back_as_a_result() {
    let f = Fixture::new();
    let tree = f.topic();
    let src = tree.join("src");
    begin_merge(&f, &src);
    advance(&f, "later");
    let refresh = blocked(&f, &tree, recovery());
    let why = "an operation is in progress (MERGE_HEAD)";
    assert_eq!(refresh, json!({"blocked":why,"files":[]}));
    f.git
        .run(&src, ["rev-parse", "--verify", "MERGE_HEAD"])
        .unwrap();
}

/// No answer from the forge is no blocked branch, and the owed claim stays for the retry.
#[test]
fn a_recovery_without_the_forge_is_an_error_that_changes_nothing() {
    let f = Fixture::new();
    f.topic();
    f.disconnect();
    still_owed(&f, recovery(), "tree");
    fs::rename(f.root.join("offline"), f.root.join("demo.git")).unwrap();
    f.ok(&["make"], recovery());
    assert_eq!(f.ok(&["list"], Value::Null)[0]["user"], next());
}

/// A merge that has not ended hides neither a forge that is away nor a bad request.
#[test]
fn a_merge_does_not_turn_another_error_into_a_result() {
    let f = Fixture::new();
    let tree = f.topic();
    begin_merge(&f, &tree.join("src"));
    let mut empty = verdict(&f.head);
    empty["create"]["verdict_heads"] = json!([]);
    still_owed(&f, empty, "bad-request");
    f.disconnect();
    still_owed(&f, recovery(), "tree");
}

#[test]
fn a_detached_checkout_without_the_forge_is_an_error() {
    let f = Fixture::new();
    let src = f.topic().join("src");
    f.git.run(&src, ["checkout", "--detach"]).unwrap();
    f.disconnect();
    still_owed(&f, recovery(), "not-clean");
}

/// The owed turn stopped in a rebase. The forge is asked first.
#[test]
fn a_rebase_that_has_not_ended_waits_for_the_forge() {
    let f = Fixture::new();
    let tree = f.topic();
    let src = tree.join("src");
    commit(&f.git, &src, "base", "own", "own");
    let mut rebase = testing::IDENTITY.to_vec();
    rebase.extend(["rebase", "origin/main"]);
    assert!(!f.git.output(&src, rebase).unwrap().ok);
    let offline = f.root.join("offline");
    f.disconnect();
    still_owed(&f, recovery(), "not-clean");
    fs::rename(offline, f.root.join("demo.git")).unwrap();
    let refresh = blocked(&f, &tree, recovery());
    let why = "detached checkout: an operation is in progress (rebase-merge)";
    assert_eq!(refresh, json!({"blocked":why,"files":[]}));
}

/// The verdict is of a head that a push replaced: the request is stale, not the checkout.
#[test]
fn a_stale_verdict_is_an_error() {
    let f = Fixture::new();
    f.topic();
    f.rebase_topic();
    still_owed(&f, verdict(&f.head), "not-clean");
}

#[test]
fn a_push_of_another_root_comes_back_as_a_result() {
    for pr in [false, true] {
        let f = Fixture::new();
        let tree = f.topic();
        f.git
            .run(&f.seed, ["checkout", "--orphan", "root"])
            .unwrap();
        f.git
            .run(&f.seed, ["rm", "-r", "-f", "--quiet", "."])
            .unwrap();
        let pushed = commit(&f.git, &f.seed, "topic", "root", "root");
        f.git
            .run(&f.seed, ["push", "--force", "origin", "root:topic"])
            .unwrap();
        let ask = if pr { verdict(&pushed) } else { recovery() };
        let refresh = blocked(&f, &tree, ask);
        let why = refresh["blocked"].as_str().unwrap();
        assert!(why.contains("has diverged from origin/topic"), "{why}");
        let files = refresh["files"].as_array().unwrap();
        assert!(files.contains(&json!("topic")), "{files:?}");
    }
}

#[test]
fn edits_in_a_detached_checkout_come_back_as_a_result() {
    for pr in [false, true] {
        let f = Fixture::new();
        let tree = f.topic();
        let src = tree.join("src");
        f.git.run(&src, ["checkout", "--detach"]).unwrap();
        fs::write(src.join("topic"), "edit").unwrap();
        let ask = if pr { verdict(&f.head) } else { recovery() };
        let refresh = blocked(&f, &tree, ask);
        let why = "detached checkout: uncommitted changes";
        assert_eq!(refresh, json!({"blocked":why,"files":["topic"]}));
    }
}

#[test]
fn only_a_turn_that_creates_can_recover() {
    let f = Fixture::new();
    let tree = f.topic();
    let mut bad = Vec::new();
    for recover in [
        Value::Null,
        json!({}),
        json!({"turn":"short"}),
        json!({"turn":7}),
    ] {
        let mut ask = recovery();
        ask["recover"] = recover;
        bad.push(ask);
    }
    for user in [build(), json!({"kind":"run","run":ID})] {
        let mut ask = recovery();
        ask["user"] = user;
        bad.push(ask);
    }
    let mut at = recovery();
    at.as_object_mut().unwrap().remove("create");
    at["at"] = f.head.clone().into();
    bad.push(at);
    let recover = recovery()["recover"].clone();
    bad.push(json!({"kind":"main","repo":"demo","user":build(),"recover":recover}));
    for ask in bad {
        f.err(&["make"], ask, "bad-request");
    }
    let mut test = copy("test", &f.head);
    test["recover"] = recover;
    f.err(&["copy"], test, "bad-request");
    assert_eq!(f.ok(&["list"], Value::Null)[0]["user"], turn("impl"));
    assert_eq!(f.head(&tree), f.head);
}
