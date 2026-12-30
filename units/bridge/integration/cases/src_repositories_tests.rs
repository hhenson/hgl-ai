/// The writer on A has pushed H. The new host B has no checkout and
/// main has advanced since the push.
#[tokio::test]
async fn reassignment_checks_the_origin_before_admitting_a_turn() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let a = root.join("host-a");
    let b = root.join("host-b");
    let remote = root.join("demo.git");
    for path in [&a, &b, &remote] {
        std::fs::create_dir(path).unwrap();
    }
    let run = |dir: &Path, args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    run(&remote, &["init", "--bare", "-b", "main"]);
    run(&a, &["init", "-b", "main"]);
    run(&a, &["remote", "add", "origin", remote.to_str().unwrap()]);
    run(&a, &["commit", "--allow-empty", "-m", "base"]);
    run(&a, &["checkout", "-b", "work/q12-original"]);
    run(&a, &["commit", "--allow-empty", "-m", "on A"]);
    let head = run(&a, &["rev-parse", "HEAD"]);
    run(&a, &["push", "origin", "work/q12-original"]);
    run(&a, &["checkout", "main"]);
    run(&a, &["commit", "--allow-empty", "-m", "later"]);
    run(&a, &["push", "origin", "main"]);
    let main = run(&a, &["rev-parse", "HEAD"]);
    assert_ne!(head, main);
    let file = b.join("host.toml");
    std::fs::write(&file, format!(
        "[bridge]\nhost='host-b'\nroles='roles'\ndata_dir='data'\n[tree]\nclone_url='{}/{{repo}}.git'\nbranch_prefix='work/'\n",
        root.display()
    )).unwrap();
    let opts = Options::load_host(&file).unwrap();
    let bus = Bus::test_bus();
    let mut request = json!({"seat":{"repo":"demo","issue":12},
        "create":{"kind":"implement","title":"renamed","base":head}});
    resume(&bus, &opts, opts.tuning, &mut request)
        .await
        .unwrap();
    assert_eq!(request["create"]["branch"], "work/q12-original");
    assert_eq!(request["create"]["base"], head);
    run(&b, &["clone", remote.to_str().unwrap(), "src"]);
    let src = b.join("src");
    assert_eq!(run(&src, &["rev-parse", "HEAD"]), main);
    run(
        &src,
        &["checkout", request["create"]["branch"].as_str().unwrap()],
    );
    assert_eq!(run(&src, &["rev-parse", "HEAD"]), head);
    // No matching task branch remains, but the repository still has H.
    run(&a, &["push", "origin", "work/q12-original:renamed"]);
    run(&a, &["push", "origin", "--delete", "work/q12-original"]);
    request["create"].as_object_mut().unwrap().remove("branch");
    resume(&bus, &opts, opts.tuning, &mut request)
        .await
        .unwrap();
    assert!(request["create"].get("branch").is_none());
    assert_eq!(request["create"]["base"], head);
    run(&src, &["commit", "--allow-empty", "-m", "local only"]);
    let local = run(&src, &["rev-parse", "HEAD"]);
    request["create"]["base"] = json!(local);
    let why = resume(&bus, &opts, opts.tuning, &mut request)
        .await
        .unwrap_err();
    assert!(why.to_string().contains(&local));
    assert_eq!(run(&src, &["rev-parse", "HEAD"]), local);
}

/// The real Git on repositories of this machine. One that is not there stands for one that
/// the login may not see: a forge can answer both alike.
#[tokio::test]
async fn git_reads_main_of_a_repository_and_of_no_other() {
    let dir = tempfile::tempdir().unwrap();
    let git = |repo: &str, args: &[&str]| {
        let at = dir.path().join(repo);
        std::fs::create_dir_all(&at).unwrap();
        let done = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(at)
            .output()
            .unwrap();
        assert!(done.status.success(), "{done:?}");
    };
    for (repo, branch) in [("whole", "main"), ("other", "topic")] {
        git(repo, &["init", "--quiet", "-b", branch]);
        git(repo, &["commit", "--quiet", "--allow-empty", "-m", "first"]);
    }
    for (repo, reads) in [("whole", true), ("other", false), ("gone", false)] {
        let url = dir.path().join(repo);
        assert_eq!(Git.reads(url.to_str().unwrap()).await, reads, "{repo}");
    }
}
