#[cfg(feature = "integration")]
#[test]
fn private_fetch_ignores_side_parents_and_does_not_use_stale_refs_on_failure() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let forge = root.join("forge");
    fs::create_dir(&forge).unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .current_dir(&forge)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    git(&["init", "-b", "main", "--template="]);
    git(&["commit", "--allow-empty", "-m", "base"]);
    git(&["checkout", "-b", "side"]);
    fs::write(forge.join("side"), "side").unwrap();
    git(&["add", "side"]);
    git(&["commit", "-m", "side"]);
    let side = git(&["rev-parse", "HEAD^{tree}"]);
    git(&["checkout", "main"]);
    fs::write(forge.join("main"), "main").unwrap();
    git(&["add", "main"]);
    git(&["commit", "-m", "main"]);
    git(&["merge", "--no-edit", "side"]);
    let main = git(&["rev-parse", "HEAD^{tree}"]);
    let commit = git(&["rev-parse", "HEAD"]);
    let local = Local::new(root.join("lane"), Default::default(), Default::default());
    let mirror = root.join("mirror");
    let read = || local.main_history(&mirror, forge.to_str().unwrap(), &Cancel::default());
    let history = read().unwrap();
    assert!(!history.contains(&side));
    assert!(history.starts_with(&format!("{commit} {main}")));
    git(&["branch", "-m", "gone"]);
    assert!(read().is_err());
}
