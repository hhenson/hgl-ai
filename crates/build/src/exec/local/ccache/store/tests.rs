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
        let inode = fs::metadata(cache.join("objects/value")).unwrap().ino();
        open().publish(&ws, tree, true).unwrap();
        assert!(!cache.exists());
        inode
    };
    let (a, b, c) = ("a".repeat(40), "b".repeat(40), "c".repeat(40));
    let older = format!("{} {a}", "1".repeat(40));
    let newer = format!("{} {b}\n{older}", "2".repeat(40));
    // A crash after a move but before the index write leaves no candidate.
    fs::create_dir_all(open().entry("1").join("cache")).unwrap();
    assert!(open().select(&older).unwrap().is_none());
    assert!(!open().entry("1").exists());
    let inode = add(&a);
    assert!(
        CxxStore::new(root, "other", 1 << 20)
            .select(&older)
            .unwrap()
            .is_none()
    );
    let reader = open().select(&older).unwrap().unwrap();
    // A drained profile takes the move-only path.
    assert_eq!(
        fs::metadata(reader.path.join("objects/value"))
            .unwrap()
            .ino(),
        inode
    );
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
    let trees = || {
        open()
            .index()
            .unwrap()
            .records
            .into_iter()
            .map(|r| r.tree)
            .collect::<Vec<_>>()
    };
    assert_eq!(trees(), [a.as_str(), b.as_str()]);
    let first = reader.path.clone();
    drop(reader);
    add(&c);
    assert!(!first.exists());
    assert_eq!(trees(), [b.as_str(), c.as_str()]);
    discard(&open().root).unwrap();
}

#[test]
fn incompatible_index_defers_collection_until_the_last_reader_leaves() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let open = || CxxStore::new(root, "demo", 8192);
    let tree = "a".repeat(40);
    let history = format!("{} {tree}", "b".repeat(40));
    let publish = |value: &str| {
        let ws = workspace(root);
        fs::write(Path::new(&ws.build).join("ccache/object"), value).unwrap();
        open().publish(&ws, &tree, false).unwrap();
    };
    publish("old");
    let old = open().select(&history).unwrap().unwrap();
    let index = open().root.join("index");
    fs::write(&index, br#"{"version":2}"#).unwrap();
    assert!(open().select(&history).unwrap().is_none());
    fs::write(&index, "[").unwrap();
    publish("new");
    assert!(open().select(&history).unwrap().is_none());
    assert!(root.join("job/build/ccache/object").exists());
    assert_eq!(fs::read_to_string(old.path.join("object")).unwrap(), "old");
    drop(old);
    publish("new");
    let new = open().select(&history).unwrap().unwrap();
    assert_eq!(fs::read_to_string(new.path.join("object")).unwrap(), "new");
    drop(new);
    discard(&open().root).unwrap();
}

#[test]
fn a_path_granted_before_an_index_reset_never_reaches_a_new_candidate() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let open = || CxxStore::new(root, "demo", 1 << 20);
    let tree = "a".repeat(40);
    let history = format!("{} {tree}", "b".repeat(40));
    open().publish(&workspace(root), &tree, false).unwrap();
    // A descendant may keep this grant after the reader lock is gone.
    let granted = open().select(&history).unwrap().unwrap().path;
    fs::remove_file(open().root.join("index")).unwrap();
    open().publish(&workspace(root), &tree, false).unwrap();
    assert!(!granted.exists());
    let replacement = open().select(&history).unwrap().unwrap().path;
    assert_ne!(replacement, granted);
    discard(&open().root).unwrap();
}

#[cfg(target_os = "macos")]
#[test]
fn an_unreclaimed_entry_blocks_collection_but_not_reads_or_slot_cleanup() {
    use crate::exec::Executor;
    use std::os::fd::AsRawFd;

    struct Immutable(File);
    impl Immutable {
        fn new(file: File) -> Self {
            // SAFETY: a fresh test file, kept open until the flag is removed.
            assert_eq!(
                unsafe { libc::fchflags(file.as_raw_fd(), libc::UF_IMMUTABLE) },
                0
            );
            Self(file)
        }
        fn unreadable(file: File) -> Self {
            file.set_permissions(fs::Permissions::from_mode(0o000))
                .unwrap();
            Self::new(file)
        }
    }
    impl Drop for Immutable {
        fn drop(&mut self) {
            // SAFETY: the test owns this open file and set its immutable bit.
            unsafe { libc::fchflags(self.0.as_raw_fd(), 0) };
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let local = Local::new(root.into(), Default::default(), Default::default());
    let open = || CxxStore::new(root, "demo", 1 << 20);
    let tree = "a".repeat(40);
    let history = format!("{} {tree}", "b".repeat(40));
    open().publish(&workspace(root), &tree, true).unwrap();
    let seed = open().select(&history).unwrap().unwrap();
    let orphan = open().entry("1");
    fs::create_dir(&orphan).unwrap();
    let immutable = Immutable::new(File::create(orphan.join("data")).unwrap());
    for (depth, lock_file, lock_dir) in [(1, true, false), (1, false, true), (80, true, true)] {
        let ws = workspace(root);
        let cache = Path::new(&ws.build).join("ccache");
        symlink(&orphan, cache.join("outside")).unwrap();
        fs::create_dir(cache.join("sibling")).unwrap();
        let sibling = Immutable::new(File::create(cache.join("sibling/other")).unwrap());
        let hidden = cache.join("d/".repeat(depth));
        fs::create_dir_all(&hidden).unwrap();
        let data = File::create(hidden.join("data")).unwrap();
        let incoming = if lock_file {
            Immutable::unreadable(data)
        } else {
            Immutable::new(data)
        };
        let directory = if lock_dir {
            Some(Immutable::unreadable(File::open(&hidden).unwrap()))
        } else {
            fs::set_permissions(&hidden, fs::Permissions::from_mode(0o000)).unwrap();
            None
        };
        if depth == 80 {
            fs::set_permissions(&cache, fs::Permissions::from_mode(0o400)).unwrap();
        }
        open().publish(&ws, &tree, false).unwrap();
        assert!(cache.exists(), "the blocked store took a second cache");
        local.cleanup(&ws).unwrap();
        assert!(!Path::new(&ws.build).exists());
        drop(directory);
        drop(incoming);
        drop(sibling);
        assert_eq!(open().select(&history).unwrap().unwrap().path, seed.path);
        assert!(orphan.exists());
        assert_eq!(
            fs::read_dir(open().root)
                .unwrap()
                .filter(|item| item.as_ref().unwrap().file_type().unwrap().is_dir())
                .count(),
            2,
            "only the seed and the original quarantine"
        );
    }
    drop(immutable);
    assert!(!open().index().unwrap().collection_blocked);
    assert!(!orphan.exists());
    drop(seed);
    discard(&open().root).unwrap();
}

#[cfg(target_os = "macos")]
#[test]
fn retained_writer_cannot_change_a_published_session_cache() {
    use std::io::Write as _;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let open = || CxxStore::new(root, "demo", 1 << 20);
    let ws = workspace(root);
    let object = Path::new(&ws.build).join("ccache/object");
    fs::write(&object, b"original").unwrap();
    let mut writer = File::options().write(true).open(&object).unwrap();
    let tree = "a".repeat(40);
    let history = format!("{} {tree}", "b".repeat(40));
    open().publish(&ws, &tree, false).unwrap();
    writer.write_all(b"modified").unwrap();
    let seed = open().select(&history).unwrap().unwrap();
    assert_eq!(fs::read(seed.path.join("object")).unwrap(), b"original");
    drop(seed);
    discard(&open().root).unwrap();
}

#[test]
fn unreadable_rejections_allow_slot_cleanup_and_the_next_seed() {
    use crate::exec::Executor;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let local = Local::new(root.into(), Default::default(), Default::default());
    let open = || CxxStore::new(root, "demo", 1 << 20);
    let tree = "a".repeat(40);
    let history = format!("{} {tree}", "b".repeat(40));
    let ws = workspace(root);
    fs::create_dir_all(&ws.tmp).unwrap();
    fs::create_dir_all(&ws.src).unwrap();
    let hidden = Path::new(&ws.build).join("ccache/hidden");
    fs::create_dir(&hidden).unwrap();
    fs::write(hidden.join("data"), "rejected").unwrap();
    fs::set_permissions(&hidden, fs::Permissions::from_mode(0o000)).unwrap();
    // A privileged process can still open mode-000 directories.
    if File::open(&hidden).is_ok() {
        fs::set_permissions(&hidden, fs::Permissions::from_mode(0o700)).unwrap();
        return;
    }
    assert!(open().publish(&ws, &tree, false).is_err());
    // Slot release depends on this cleanup succeeding on the first try.
    local.cleanup(&ws).unwrap();
    assert!(!Path::new(&ws.build).exists());
    assert!(!Path::new(&ws.tmp).exists());
    assert!(Path::new(&ws.src).is_dir());
    assert!(open().select(&history).unwrap().is_none());
    // Also cover a crash after moving a legacy entry but before indexing it.
    let orphan = open().entry("1").join("cache/hidden");
    fs::create_dir_all(&orphan).unwrap();
    fs::set_permissions(&orphan, fs::Permissions::from_mode(0o000)).unwrap();
    let fresh = workspace(root);
    fs::write(Path::new(&fresh.build).join("ccache/object"), "ok").unwrap();
    open().publish(&fresh, &tree, false).unwrap();
    let seed = open().select(&history).unwrap().unwrap();
    assert_eq!(fs::read_to_string(seed.path.join("object")).unwrap(), "ok");
    for reject_root in [false, true, false] {
        let ws = workspace(root);
        fs::create_dir(&hidden).unwrap();
        fs::write(hidden.join("data"), "rejected").unwrap();
        let rejected = if reject_root {
            hidden.parent().unwrap()
        } else {
            &hidden
        };
        fs::set_permissions(rejected, fs::Permissions::from_mode(0o000)).unwrap();
        assert!(open().publish(&ws, &tree, false).is_err());
        local.cleanup(&ws).unwrap();
        assert_eq!(open().select(&history).unwrap().unwrap().path, seed.path);
        let entries = fs::read_dir(open().root)
            .unwrap()
            .filter(|item| item.as_ref().unwrap().file_type().unwrap().is_dir())
            .count();
        assert_eq!(entries, 1, "only the seed remains");
    }
    drop(seed);
    discard(&root.join("job")).unwrap();
    discard(&open().root).unwrap();
}

#[cfg(all(target_os = "macos", feature = "integration-tests"))]
#[test]
#[ignore = "native: run as the builder account outside any Seatbelt profile"]
fn profiled_step_reads_only_its_seed() {
    use crate::exec::{Executor, StepSpec};
    assert!(!hgl_ai_seatbelt::probe::is_confined().unwrap());
    // The shared Darwin temp directory is already visible to steps.
    let tmp = tempfile::tempdir_in(hgl_ai_seatbelt::service_home().unwrap()).unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let local = Local::new(root.join("builder"), Default::default(), Default::default())
        .rust(false)
        .require_seatbelt(true)
        .recorded_with(hgl_ai_cap::Method::Rlimit)
        .unwrap();
    let open = || CxxStore::new(local.root(), "demo", 1 << 20);
    for (tree, value) in [('a', "first"), ('b', "second")] {
        let ws = workspace(&root);
        fs::write(Path::new(&ws.build).join("ccache/object"), value).unwrap();
        open()
            .publish(&ws, &tree.to_string().repeat(40), false)
            .unwrap();
    }
    let seed = open()
        .select(&format!("{} {}", "1".repeat(40), "a".repeat(40)))
        .unwrap()
        .unwrap();
    let other_id = open().index().unwrap().records[1].id.clone();
    let other = open().entry(&other_id).join("cache/object");
    assert_eq!(fs::read_to_string(&other).unwrap(), "second");
    let ws = workspace(&root);
    fs::create_dir_all(&ws.src).unwrap();
    fs::create_dir_all(&ws.tmp).unwrap();
    let step = StepSpec {
        cxx_seed: Some(seed.path.clone()),
        limit_slice: false,
        track_profile: false,
        slice: None,
        scratch: None,
        cargo: None,
        name: "ccache".into(),
        script: r#"set -e
test "$(cat "$SEED/object")" = first
if chmod u+w "$SEED/object" 2>/dev/null; then exit 2; fi
if (echo changed > "$SEED/object") 2>/dev/null; then exit 3; fi
if cat "$OTHER" >/dev/null 2>&1; then exit 4; fi
if cat "$INDEX" >/dev/null 2>&1; then exit 5; fi
"#
        .into(),
        cwd: ".".into(),
        env: vec![
            ("SEED".into(), seed.path.display().to_string()),
            ("OTHER".into(), other.display().to_string()),
            (
                "INDEX".into(),
                open().root.join("index").display().to_string(),
            ),
        ],
        mem_bytes: 1 << 30,
        time: Duration::from_secs(60),
        address_limit: false,
        macos_debug: false,
    };
    let run = local.run_step(&ws, &step, &root.join("step.log"), &Cancel::default());
    assert_eq!(run.exit, Some(0), "{run:?}");
    drop(seed);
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
        assert!(store().publish(&ws, &"a".repeat(40), false).is_err());
        assert!(store().index().unwrap().records.is_empty());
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
