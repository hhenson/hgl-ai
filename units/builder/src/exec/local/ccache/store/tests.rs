use super::*;
use std::cell::RefCell;
use std::os::unix::fs::symlink;

thread_local! {
    /// A directory that is a mount of its own to this test, on a host with one file system.
    static MOUNT: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
    /// A directory that this test cannot remove.
    static STUCK: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

/// `EXDEV` where [`MOUNT`] has one of the two paths and not the other.
pub(super) fn same_mount(from: &Path, to: &Path) -> io::Result<()> {
    let crosses = MOUNT.with_borrow(|at| {
        at.as_ref()
            .is_some_and(|at| from.starts_with(at) != to.starts_with(at))
    });
    if crosses {
        return Err(rustix::io::Errno::XDEV.into());
    }
    Ok(())
}

pub(super) fn removable(path: &Path) -> io::Result<()> {
    if STUCK.with_borrow(|at| at.as_deref() == Some(path)) {
        return Err(io::Error::other("stuck"));
    }
    Ok(())
}

fn workspace(root: &Path) -> Workspace {
    let job = root.join("job");
    fs::create_dir_all(job.join("build/ccache")).unwrap();
    workspace_at(&job)
}

fn workspace_at(job: &Path) -> Workspace {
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

/// A checkout as tree makes it below its work root `work`, with a build's cache in it.
pub(in crate::exec::local::ccache) fn tree_workspace(work: &Path, task: &str) -> Workspace {
    let job = work.join(".tasks").join(task).join(task);
    let gitdir = work.join("clones/demo/worktrees").join(task);
    for dir in ["src", "build/ccache", "tmp"] {
        fs::create_dir_all(job.join(dir)).unwrap();
    }
    fs::create_dir_all(&gitdir).unwrap();
    let link = job.join("src/.git");
    fs::write(&link, format!("gitdir: {}\n", gitdir.display())).unwrap();
    fs::write(gitdir.join("commondir"), "../..\n").unwrap();
    fs::write(gitdir.join("gitdir"), format!("{}\n", link.display())).unwrap();
    workspace_at(&job)
}

/// A directory for the lane's root on another file system than the checkouts, where this
/// host has one.
pub(in crate::exec::local::ccache) fn other_disk() -> tempfile::TempDir {
    tempfile::tempdir_in("/dev/shm").unwrap_or_else(|_| tempfile::tempdir().unwrap())
}

/// hgl-ai#6257: no build saved its cache where the lane's root was another mount than the
/// checkouts. With one file system here, [`MOUNT`] stands for the other.
#[test]
fn the_store_is_on_the_disk_of_the_checkouts_and_the_former_one_is_cleared() {
    let (lane, disk) = (other_disk(), tempfile::tempdir().unwrap());
    let work = disk.path().canonicalize().unwrap();
    let dev = |path: &Path| fs::metadata(path).unwrap().dev();
    if dev(lane.path()) == dev(&work) {
        MOUNT.set(Some(lane.path().into()));
    }
    let local = Local::new(lane.path().into(), Default::default(), Default::default());
    let local = local.cxx_cache_gib(1);
    let tree = "a".repeat(40);
    let history = format!("{} {tree}", "b".repeat(40));

    // Two caches from before the move, one with a reader.
    let former = || CxxStore::new(lane.path(), "demo", 1 << 20);
    let old = "c".repeat(40);
    for tree in [&old, &tree] {
        former()
            .publish(&workspace(lane.path()), tree, true)
            .unwrap();
    }
    let reader = former().select(&history).unwrap().unwrap();

    let ws = tree_workspace(&work, "demo#1");
    let cache = Path::new(&ws.build).join("ccache");
    fs::write(cache.join("object"), "compiled").unwrap();
    let store = local.store_for(&ws, "demo");
    // Not the store of before.
    let error = former().publish(&ws, &tree, true).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::CrossesDevices, "{error}");
    assert!(cache.join("object").exists());
    assert_eq!(store.publish(&ws, &tree, true).unwrap(), None);
    assert!(!cache.exists());
    let seed = local.store_for(&ws, "demo").select(&history).unwrap();
    let seed = seed.unwrap();
    assert!(seed.path.starts_with(work.join(".builder/cxx-store")));
    assert_eq!(fs::read(seed.path.join("object")).unwrap(), b"compiled");

    let left = || former().index().unwrap().records.len();
    assert!(reader.path.is_dir());
    assert_eq!(left(), 1);
    drop(reader);
    drop(local.store_for(&ws, "demo"));
    assert_eq!(left(), 0);
    drop(seed);
    discard(&work.join(".builder/cxx-store")).unwrap();
}

/// hgl-ai#6271, review 15013: a store cleared as the former one was the store in use.
#[test]
fn a_store_that_two_paths_lead_to_is_not_cleared_as_the_former_one() {
    let tmp = tempfile::tempdir().unwrap();
    let work = tmp.path().canonicalize().unwrap();
    let lane = work.join("lane");
    fs::create_dir(work.join(".builder")).unwrap();
    symlink(work.join(".builder"), &lane).unwrap();
    let local = Local::new(lane, Default::default(), Default::default()).cxx_cache_gib(1);
    let tree = "a".repeat(40);
    let history = format!("{} {tree}", "b".repeat(40));
    let ws = tree_workspace(&work, "demo#1");
    let store = local.store_for(&ws, "demo");
    assert_eq!(store.publish(&ws, &tree, true).unwrap(), None);
    let store = local.store_for(&ws, "demo");
    assert!(store.select(&history).unwrap().is_some());
    discard(&store.root).unwrap();
}

#[test]
fn a_link_in_place_of_the_stores_directories_is_not_followed() {
    for name in [".builder", ".builder/cxx-store"] {
        let (lane, disk) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let work = disk.path().canonicalize().unwrap();
        let tree = "a".repeat(40);
        let former = || CxxStore::new(lane.path(), "demo", 1 << 20);
        former()
            .publish(&workspace(lane.path()), &tree, true)
            .unwrap();
        let outside = work.join("outside");
        fs::create_dir_all(outside.join("entry-1")).unwrap();
        let link = work.join(name);
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        symlink(&outside, &link).unwrap();

        let local = Local::new(lane.path().into(), Default::default(), Default::default());
        let local = local.cxx_cache_gib(1);
        let ws = tree_workspace(&work, "demo#1");
        let store = local.store_for(&ws, "demo");
        let error = store.publish(&ws, &tree, true).unwrap_err().to_string();
        assert!(error.contains("without following a link"), "{error}");
        assert!(Path::new(&ws.build).join("ccache").exists());
        let names: Vec<_> = fs::read_dir(&outside)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["entry-1"], "{name}");
        // With no store in its place, the former one stays.
        assert_eq!(former().index().unwrap().records.len(), 1);
        discard(&former().root).unwrap();
    }
}

/// hgl-ai#6271, review 15010: the index is written before an eviction is removed.
#[test]
fn a_failed_eviction_is_no_failed_save_and_the_next_sweep_removes_it() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    // One empty cache fits.
    let open = || CxxStore::new(root, "demo", 4096);
    let trees = [("a", "1"), ("b", "2")].map(|(t, c)| (t.repeat(40), c.repeat(40)));
    let publish = |tree: &str| open().publish(&workspace(root), tree, true).unwrap();
    assert_eq!(publish(&trees[0].0), None);
    let first = open().entry(&open().index().unwrap().records[0].id);
    STUCK.set(Some(first.clone()));
    assert_eq!(publish(&trees[1].0), None);
    let history = format!("{} {}", trees[1].1, trees[1].0);
    assert!(open().select(&history).unwrap().is_some());
    assert!(first.exists());
    assert!(open().index().unwrap().collection_blocked);
    STUCK.set(None);
    assert!(!open().index().unwrap().collection_blocked);
    assert!(!first.exists());
    discard(&open().root).unwrap();
}

#[test]
fn disabled_and_foreground_runs_leave_the_store_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let local = Local::new(
        tmp.path().join("lane"),
        Default::default(),
        Default::default(),
    )
    .recorded_with(crate::cap::Method::Rlimit)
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

/// hgl-ai#2189: a build holds its place here, so it never waits for another's lock.
#[test]
fn a_taken_lock_is_an_answer_at_once_and_the_next_try_has_it() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let open = || CxxStore::new(root, "demo", 1 << 20);
    let tree = "a".repeat(40);
    let history = format!("{} {tree}", "b".repeat(40));
    let mirror = root.join("mirror.git");
    let held = [open().root.join("store.lock"), root.join("mirror.lock")]
        .map(|path| FileLock::lock(&path).unwrap());
    let local = Local::new(root.join("lane"), Default::default(), Default::default());
    let ws = workspace(root);
    // With a wait in any of the three, this thread, which holds the locks, stops here.
    for error in [
        open().select(&history).err().unwrap(),
        open().publish(&ws, &tree, true).unwrap_err(),
        local
            .main_history(&mirror, "", &Cancel::default())
            .unwrap_err(),
    ] {
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock, "{error}");
    }
    assert!(!mirror.exists(), "the fetch began without its lock");
    assert!(Path::new(&ws.build).join("ccache").exists());
    drop(held);
    open().publish(&ws, &tree, true).unwrap();
    let seed = open().select(&history).unwrap();
    assert!(seed.is_some());
    drop(seed);
    discard(&open().root).unwrap();
}

#[test]
fn history_stops_at_the_first_proven_seed() {
    let tmp = tempfile::tempdir().unwrap();
    let store = CxxStore::new(tmp.path(), "demo", 1 << 20);
    assert!(store.pages(|_| panic!("empty index")).unwrap().is_none());
    let tree = "a".repeat(40);
    CxxStore::new(tmp.path(), "demo", 1 << 20)
        .publish(&workspace(tmp.path()), &tree, true)
        .unwrap();
    let tip = format!("{} {tree}", "1".repeat(40));
    let seed = store
        .pages(|from| {
            assert_eq!(from, "refs/heads/input");
            Ok(tip.clone())
        })
        .unwrap()
        .unwrap();
    let newer = format!("{} {tree}", "2".repeat(40));
    let next = store
        .pages(|from| {
            if from == "refs/heads/input" {
                Ok(newer.clone())
            } else {
                assert_eq!(from, "2".repeat(40));
                Ok(tip.clone())
            }
        })
        .unwrap()
        .unwrap();
    assert_ne!(seed.commit, next.commit);
    assert!(store.select(&tip).unwrap().is_none());
    drop((seed, next));
    discard(&store.root).unwrap();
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
        open().publish(&ws, &tree, false).unwrap()
    };
    assert_eq!(publish("old"), None);
    let old = open().select(&history).unwrap().unwrap();
    let index = open().root.join("index");
    fs::write(&index, br#"{"version":2}"#).unwrap();
    assert!(open().select(&history).unwrap().is_none());
    fs::write(&index, "[").unwrap();
    assert_eq!(
        publish("new"),
        Some("collection blocked by unindexed entry")
    );
    assert!(open().select(&history).unwrap().is_none());
    assert!(root.join("job/build/ccache/object").exists());
    assert_eq!(fs::read_to_string(old.path.join("object")).unwrap(), "old");
    drop(old);
    assert_eq!(publish("new"), None);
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
fn identity_and_access(path: &Path) -> (u64, u16, u32) {
    let stat = rustix::fs::lstat(path).unwrap();
    (stat.st_ino, stat.st_mode, stat.st_flags)
}

#[cfg(target_os = "macos")]
#[test]
fn an_unreclaimed_entry_blocks_collection_but_not_reads_or_slot_cleanup() {
    use crate::exec::Executor;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let local = Local::new(root.into(), Default::default(), Default::default());
    let open = || CxxStore::new(root, "demo", 1 << 20);
    let tree = "a".repeat(40);
    let history = format!("{} {tree}", "b".repeat(40));
    let first = workspace(root);
    fs::write(Path::new(&first.build).join("ccache/object"), "seed").unwrap();
    open().publish(&first, &tree, true).unwrap();
    let seed = open().select(&history).unwrap().unwrap();

    // An unindexed entry may still be held by an earlier supervisor.
    let orphan = open().entry("1");
    fs::create_dir_all(orphan.join("cache")).unwrap();
    let reader = FileLock::shared(&orphan.join("reader")).unwrap();
    for mode in [0o700, 0o000, 0o700] {
        let ws = workspace(root);
        let cache = Path::new(&ws.build).join("ccache");
        let hidden = cache.join("hidden");
        fs::create_dir(&hidden).unwrap();
        fs::write(hidden.join("data"), "rejected").unwrap();
        fs::set_permissions(&hidden, fs::Permissions::from_mode(mode)).unwrap();
        let before = [&cache, &hidden].map(|path| identity_and_access(path));
        open().publish(&ws, &tree, false).unwrap();
        assert_eq!(
            [&cache, &hidden].map(|path| identity_and_access(path)),
            before
        );
        if mode == 0 {
            // The fixture restores its own permissions for teardown.
            fs::set_permissions(&hidden, fs::Permissions::from_mode(0o700)).unwrap();
            discard(&cache).unwrap();
        } else {
            local.cleanup(&ws).unwrap();
            assert!(!Path::new(&ws.build).exists());
        }
        let selected = open().select(&history).unwrap().unwrap();
        assert_eq!(selected.path, seed.path);
        assert_eq!(fs::read(selected.path.join("object")).unwrap(), b"seed");
        let index = open().index().unwrap();
        assert!(index.collection_blocked);
        assert_eq!(index.records.len(), 1);
    }
    drop(reader);
    let next = workspace(root);
    open().publish(&next, &tree, true).unwrap();
    assert!(!Path::new(&next.build).join("ccache").exists());
    assert!(!orphan.exists());
    let index = open().index().unwrap();
    assert!(!index.collection_blocked);
    assert_eq!(index.records.len(), 2);
    drop(index);
    drop(seed);
    discard(&open().root).unwrap();
}

#[cfg(target_os = "macos")]
#[test]
fn an_immutable_unindexed_entry_blocks_collection_until_removal_succeeds() {
    use crate::exec::Executor;
    use std::os::fd::AsRawFd;

    struct Immutable(File, u32);
    impl Drop for Immutable {
        fn drop(&mut self) {
            // SAFETY: restore the fixture's original flags even on panic.
            unsafe { libc::fchflags(self.0.as_raw_fd(), self.1) };
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let local = Local::new(root.into(), Default::default(), Default::default());
    let open = || CxxStore::new(root, "demo", 1 << 20);
    let tree = "a".repeat(40);
    let history = format!("{} {tree}", "b".repeat(40));
    let first = workspace(root);
    fs::write(Path::new(&first.build).join("ccache/object"), "seed").unwrap();
    open().publish(&first, &tree, true).unwrap();
    let seed = open().select(&history).unwrap().unwrap();

    // No reader holds this entry. Each sweep attempts to remove it.
    let orphan = open().entry("1");
    let outer = orphan.join("cache");
    let inner = outer.join("objects");
    let unreadable = inner.join("unreadable");
    let readable = unreadable.join("readable");
    fs::create_dir_all(&readable).unwrap();
    let object = readable.join("object");
    let file = File::create_new(&object).unwrap();
    let flags = rustix::fs::fstat(&file).unwrap().st_flags;
    // SAFETY: the fixture created and holds this file through flag restoration.
    assert_eq!(
        unsafe { libc::fchflags(file.as_raw_fd(), flags | libc::UF_IMMUTABLE) },
        0
    );
    let immutable = Immutable(file, flags);
    // Force the initial discard to stop at the outer directory. Exercise
    // both repair paths with group, other and sticky bits to preserve.
    let modes = [
        (&readable, 0o1555),
        (&unreadable, 0o1055),
        (&inner, 0o0555),
        (&outer, 0o0000),
    ];
    for (dir, mode) in modes {
        fs::set_permissions(dir, fs::Permissions::from_mode(mode)).unwrap();
    }
    for _ in 0..3 {
        let ws = workspace(root);
        let incoming = Path::new(&ws.build).join("ccache/object");
        fs::write(&incoming, "incoming").unwrap();
        open().publish(&ws, &tree, false).unwrap();
        assert_eq!(fs::read(&incoming).unwrap(), b"incoming");
        local.cleanup(&ws).unwrap();
        assert!(!Path::new(&ws.build).exists());
        let selected = open().select(&history).unwrap().unwrap();
        assert_eq!(selected.path, seed.path);
        assert_eq!(fs::read(selected.path.join("object")).unwrap(), b"seed");
        let index = open().index().unwrap();
        assert!(index.collection_blocked);
        assert_eq!(index.records.len(), 1);
        assert!(orphan.is_dir());
        for (dir, mode) in modes {
            assert_eq!(
                fs::metadata(dir).unwrap().mode() & 0o7777,
                mode | 0o700,
                "{dir:?}"
            );
        }
        assert_eq!(identity_and_access(&object).2, flags | libc::UF_IMMUTABLE);
    }
    drop(immutable);
    assert_eq!(identity_and_access(&object).2, flags);
    let next = workspace(root);
    open().publish(&next, &tree, false).unwrap();
    assert!(!Path::new(&next.build).join("ccache").exists());
    assert!(!orphan.exists());
    assert_eq!(open().index().unwrap().records.len(), 2);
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
    assert!(!hidden.parent().unwrap().exists());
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
    for reject_root in [false, false, true] {
        let ws = workspace(root);
        fs::create_dir(&hidden).unwrap();
        fs::write(hidden.join("data"), "rejected").unwrap();
        let rejected = if reject_root {
            hidden.parent().unwrap()
        } else {
            &hidden
        };
        fs::set_permissions(rejected, fs::Permissions::from_mode(0o000)).unwrap();
        #[cfg(target_os = "macos")]
        let before = identity_and_access(rejected);
        assert!(open().publish(&ws, &tree, false).is_err());
        let entries = fs::read_dir(open().root)
            .unwrap()
            .filter(|item| item.as_ref().unwrap().file_type().unwrap().is_dir())
            .count();
        assert_eq!(entries, 1, "only the seed remains");
        #[cfg(target_os = "macos")]
        if reject_root {
            // Darwin refused the move. Only undo the fixture's chmod.
            assert_eq!(identity_and_access(rejected), before);
            fs::set_permissions(rejected, fs::Permissions::from_mode(0o700)).unwrap();
            assert_eq!(fs::read(hidden.join("data")).unwrap(), b"rejected");
            continue;
        }
        local.cleanup(&ws).unwrap();
        assert_eq!(open().select(&history).unwrap().unwrap().path, seed.path);
    }
    drop(seed);
    discard(&root.join("job")).unwrap();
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

#[test]
fn trimmed_and_oversized_caches_are_rejected_with_reason() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let open = || CxxStore::new(root, "demo", 1 << 20);
    let tree = "a".repeat(40);
    let history = format!("{} {tree}", "b".repeat(40));

    // Counter 30 (`cleanups_performed`) non-zero means ccache trimmed this cache.
    let ws = workspace(root);
    let shard = Path::new(&ws.build).join("ccache/0");
    fs::create_dir(&shard).unwrap();
    fs::write(shard.join("stats"), format!("{}1\n", "0\n".repeat(29))).unwrap();
    let err = open().publish(&ws, &tree, false).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("incomplete C++ cache after cleanup"), "{msg}");
    assert!(open().index().unwrap().records.is_empty());
    assert!(!Path::new(&ws.build).join("ccache").exists());

    // A cache larger than the store budget is rejected with an error.
    let ws = workspace(root);
    let shard = Path::new(&ws.build).join("ccache/0");
    fs::create_dir(&shard).unwrap();
    fs::write(shard.join("stats"), "0\n".repeat(30)).unwrap();
    let err = CxxStore::new(root, "demo", 4096)
        .publish(&ws, &tree, false)
        .unwrap_err();
    assert!(err.to_string().contains("exceeds store limit"), "{err}");
    assert!(open().index().unwrap().records.is_empty());

    // An untrimmed cache within budget publishes and becomes the seed on main.
    let ws = workspace(root);
    let shard = Path::new(&ws.build).join("ccache/0");
    fs::create_dir(&shard).unwrap();
    fs::write(shard.join("stats"), "0\n".repeat(30)).unwrap();
    open().publish(&ws, &tree, false).unwrap();
    let seed = open().select(&history).unwrap().unwrap();
    assert_eq!(seed.commit, "b".repeat(40));
    drop(seed);
    discard(&open().root).unwrap();
}

#[test]
fn a_newer_candidate_renews_the_seed_for_an_unchanged_main_tree() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let open = || CxxStore::new(root, "demo", 1 << 20);
    let tree = "a".repeat(40);
    let main = "b".repeat(40);
    let history = format!("{main} {tree}");
    let stale = format!("{} {}", "1".repeat(40), "2".repeat(40));

    let first_ws = workspace(root);
    fs::write(Path::new(&first_ws.build).join("ccache/object"), "old").unwrap();
    open().publish(&first_ws, &tree, false).unwrap();
    let first = open().select(&history).unwrap().unwrap();
    assert_eq!(first.commit, main);
    assert_eq!(
        fs::read_to_string(first.path.join("object")).unwrap(),
        "old"
    );

    // A second publication for the same tree renews the seed even on unchanged main.
    let second_ws = workspace(root);
    fs::write(Path::new(&second_ws.build).join("ccache/object"), "new").unwrap();
    open().publish(&second_ws, &tree, false).unwrap();
    let second = open().select(&history).unwrap().unwrap();
    assert_eq!(second.commit, main);
    assert_ne!(second.path, first.path);
    assert_eq!(
        fs::read_to_string(second.path.join("object")).unwrap(),
        "new"
    );

    // Stale history without the current seed commit still refuses rollback.
    assert!(open().select(&stale).unwrap().is_none());
    drop((first, second));
    discard(&open().root).unwrap();
}

crate::integration_items!("src_exec_local_ccache_store_tests.rs");
