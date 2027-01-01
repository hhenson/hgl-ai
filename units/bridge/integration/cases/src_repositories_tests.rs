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
