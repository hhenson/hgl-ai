use super::*;
use std::os::unix::fs::symlink;

fn workspace(root: &Path) -> Workspace {
    let job = root.join("job");
    fs::create_dir_all(job.join("build/ccache")).unwrap();
    Workspace {
        src: job.join("src").display().to_string(),
        build: job.join("build").display().to_string(),
        tmp: job.join("tmp").display().to_string(),
        job: Some(job.display().to_string()),
        clone: None,
        base_sha: None,
        slot: true,
    }
}

#[test]
fn disabled_and_foreground_runs_leave_the_store_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let local = Local::new(
        tmp.path().join("lane"),
        Default::default(),
        Default::default(),
    )
    .recorded_with(hgl_ai_cap::Method::Rlimit)
    .unwrap();
    let mut ws = workspace(tmp.path());
    assert!(
        local
            .open_store(&ws, "demo", "", &Cancel::default())
            .is_none()
    );
    ws.job = None;
    assert!(
        local
            .cxx_cache_gib(1)
            .open_store(&ws, "demo", "", &Cancel::default())
            .is_none()
    );
    assert!(!tmp.path().join("lane/cxx-store").exists());
    assert!(!tmp.path().join("lane/fetch.1").exists());
}

#[test]
fn promotions_follow_main_and_eviction_respects_readers_across_reopens() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let open = || CxxStore::new(root, "demo", 3 * 4096 * 2);
    let add = |tree: &str| {
        let ws = workspace(root);
        let cache = Path::new(&ws.build).join("ccache");
        fs::create_dir(cache.join("objects")).unwrap();
        fs::write(cache.join("objects/value"), tree).unwrap();
        open().publish(&ws, tree).unwrap();
        assert!(!cache.exists());
    };
    let (a, b, c) = ("a".repeat(40), "b".repeat(40), "c".repeat(40));
    let older = format!("{} {a}", "1".repeat(40));
    let newer = format!("{} {b}\n{older}", "2".repeat(40));
    // A crash after a move but before the index write leaves no candidate.
    fs::create_dir_all(open().entry(1).join("cache")).unwrap();
    assert!(open().select(&older).unwrap().is_none());
    assert!(!open().entry(1).exists());
    add(&a);
    assert!(
        CxxStore::new(root, "other", 1 << 20)
            .select(&older)
            .unwrap()
            .is_none()
    );
    let reader = open().select(&older).unwrap().unwrap();
    for p in [
        reader.path.clone(),
        reader.path.join("objects"),
        reader.path.join("objects/value"),
    ] {
        assert_eq!(fs::metadata(p).unwrap().mode() & 0o222, 0);
    }
    add(&b);
    assert_eq!(
        open().select(&older).unwrap().unwrap().commit,
        "1".repeat(40)
    );
    assert_eq!(
        open().select(&newer).unwrap().unwrap().commit,
        "2".repeat(40)
    );
    assert!(open().select(&older).unwrap().is_none());
    add(&c);
    assert_eq!(
        fs::read_to_string(reader.path.join("objects/value")).unwrap(),
        a
    );
    assert!(!open().entry(3).exists());
    drop(reader);
    add(&c);
    assert!(!open().entry(1).exists());
    assert!(open().entry(2).exists());
    assert!(open().entry(3).exists());
    discard(&open().root).unwrap();
}

#[test]
fn links_special_files_and_redirected_build_roots_never_enter_the_index() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let store = || CxxStore::new(root, "demo", 1 << 20);
    let external = root.join("external");
    fs::write(&external, "unchanged").unwrap();
    for kind in ["link", "hard", "fifo", "root", "parent"] {
        let ws = workspace(root);
        let build = Path::new(&ws.build);
        let cache = build.join("ccache");
        let entry = cache.join("entry");
        match kind {
            "link" => symlink(&external, entry).unwrap(),
            "hard" => fs::hard_link(&external, entry).unwrap(),
            "fifo" => {
                let path = std::ffi::CString::new(entry.as_os_str().as_encoded_bytes()).unwrap();
                // SAFETY: path is NUL-terminated and live through the call.
                assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
            }
            "root" => {
                fs::remove_dir(&cache).unwrap();
                symlink(root, cache).unwrap();
            }
            _ => {
                fs::rename(build, root.join("outside")).unwrap();
                symlink(root.join("outside"), build).unwrap();
            }
        }
        assert!(store().publish(&ws, &"a".repeat(40)).is_err());
        assert!(store().index().unwrap().1.is_empty());
        assert!(!fs::metadata(&external).unwrap().permissions().readonly());
        assert_eq!(fs::read_to_string(&external).unwrap(), "unchanged");
    }
    assert!(root.join("outside/ccache").exists());
}

#[cfg(feature = "integration-tests")]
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
