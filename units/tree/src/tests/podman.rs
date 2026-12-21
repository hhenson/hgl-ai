//! Removal of storage owned by subordinate UIDs, with rootless podman. A module of its own:
//! `tests.toml` runs it as a Linux step that needs `tool:podman`.
use super::*;

#[test]
fn removal_uses_rootless_podman_for_subordinate_uid_storage() {
    use std::os::unix::fs::PermissionsExt as _;
    use std::process::Command;

    struct UnshareCleanup(PathBuf);
    impl Drop for UnshareCleanup {
        fn drop(&mut self) {
            let _ = Command::new("podman")
                .args(["unshare", "rm", "-rf", "--"])
                .arg(&self.0)
                .status();
        }
    }

    let e = env();
    let c = e
        .trees
        .create(&seat("w1"), &task(1361), &implement("Rootless storage"))
        .unwrap();
    let _cleanup = UnshareCleanup(c.dir.clone());
    let storage = c.dir.join("tmp/two-uid-test/storage");
    let overlay = storage.join("overlay");
    std::fs::create_dir_all(&overlay).unwrap();
    std::fs::write(overlay.join("layer"), "rootless").unwrap();
    let outside = e.root.join("outside-subordinate");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("kept"), "keep me").unwrap();
    std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o500)).unwrap();
    std::os::unix::fs::symlink(&outside, storage.join("external")).unwrap();
    let chown = Command::new("podman")
        .args(["unshare", "chown", "-R", "1:1", "--"])
        .arg(&storage)
        .output()
        .unwrap();
    assert!(
        chown.status.success(),
        "{}",
        String::from_utf8_lossy(&chown.stderr)
    );
    let chmod = Command::new("podman")
        .args(["unshare", "chmod", "0555", "--"])
        .arg(&overlay)
        .output()
        .unwrap();
    assert!(
        chmod.status.success(),
        "{}",
        String::from_utf8_lossy(&chmod.stderr)
    );

    e.trees.remove(&seat("w1"), &task(1361), false).unwrap();

    assert!(!c.dir.exists());
    assert_eq!(
        std::fs::read_to_string(outside.join("kept")).unwrap(),
        "keep me"
    );
    assert_eq!(
        std::fs::metadata(&outside).unwrap().permissions().mode() & 0o777,
        0o500
    );
    std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn deep_rename_retries_for_subordinate_parent_or_child() {
    use std::process::Command;

    struct UnshareCleanup(PathBuf);
    impl Drop for UnshareCleanup {
        fn drop(&mut self) {
            let _ = Command::new("podman")
                .args(["unshare", "rm", "-rf", "--"])
                .arg(&self.0)
                .status();
        }
    }

    for (case, subordinate_parent) in [true, false].into_iter().enumerate() {
        let e = env();
        let c = e
            .trees
            .create(
                &seat("w1"),
                &task(13_630 + case as u64),
                &implement("Deep rename"),
            )
            .unwrap();
        let _cleanup = UnshareCleanup(c.dir.clone());
        let mut chain = Vec::new();
        let mut path = c.dir.clone();
        for depth in 1..=crate::confined::REMOVE_OPEN {
            path.push(format!("d{depth}"));
            chain.push(path.clone());
        }
        std::fs::create_dir_all(&chain[crate::confined::REMOVE_OPEN - 1]).unwrap();
        let blocked = if subordinate_parent {
            &chain[crate::confined::REMOVE_OPEN - 2]
        } else {
            &chain[crate::confined::REMOVE_OPEN - 1]
        };
        let chown = Command::new("podman")
            .args(["unshare", "chown", "1:1", "--"])
            .arg(blocked)
            .output()
            .unwrap();
        assert!(
            chown.status.success(),
            "{}",
            String::from_utf8_lossy(&chown.stderr)
        );
        let parent = std::fs::File::open(c.dir.parent().unwrap()).unwrap();
        use std::os::unix::ffi::OsStrExt as _;
        let name = std::ffi::CString::new(c.dir.file_name().unwrap().as_bytes()).unwrap();
        let error = crate::confined::remove_at_detailed(&parent, &name).unwrap_err();
        assert_eq!(error.errno, rustix::io::Errno::ACCESS);
        assert!(!error.parent);
        use std::os::unix::fs::MetadataExt as _;
        assert_eq!(error.uid, std::fs::metadata(blocked).unwrap().uid());
        assert_eq!(error.path, blocked.strip_prefix(&c.dir).unwrap());

        e.trees
            .remove(&seat("w1"), &task(13_630 + case as u64), false)
            .unwrap();
        assert!(!c.dir.exists(), "subordinate_parent={subordinate_parent}");
    }
}
