#[cfg(target_os = "linux")]
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::process::Command;

#[cfg(target_os = "linux")]
use hgl_ai_kit::redact::single_line;

use crate::{Layout, Result, TreeError};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct UidRange {
    start: u32,
    len: u32,
}

impl UidRange {
    fn contains(self, uid: u32) -> bool {
        uid >= self.start && uid - self.start < self.len
    }
}

pub(crate) fn remove_dir(layout: &Layout, dir: &Path) -> Result<()> {
    remove_with_parent(layout, dir, false)
}

/// Only a copied build's own directories may need temporary write access
/// to unlink a marked child. Keep the original mode for the surviving output.
pub(crate) fn remove_seeded_child(layout: &Layout, dir: &Path) -> Result<()> {
    remove_with_parent(layout, dir, true)
}

fn remove_with_parent(layout: &Layout, dir: &Path, seeded: bool) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

    let Some(dir) = existing_dir(layout, dir)? else {
        return Ok(());
    };
    let parent = dir.parent().expect("a confined directory has a parent");
    let name = dir.file_name().expect("a confined directory has a name");
    let parent_fd = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(parent)
        .map_err(|e| TreeError::io(parent, e))?;
    use std::os::unix::ffi::OsStrExt as _;
    let name = std::ffi::CString::new(name.as_bytes())
        .map_err(|e| TreeError::io(&dir, io::Error::other(e)))?;
    let mut restore = None;
    if seeded {
        let meta = parent_fd.metadata().map_err(|e| TreeError::io(parent, e))?;
        let mode = meta.permissions().mode();
        if meta.uid() == unsafe { libc::geteuid() } && mode & 0o200 == 0 {
            parent_fd
                .set_permissions(std::fs::Permissions::from_mode(mode | 0o200))
                .map_err(|e| TreeError::io(parent, e))?;
            restore = Some(meta.permissions());
        }
    }
    let removed = crate::confined::remove_at_detailed(&parent_fd, &name);
    if let Some(mode) = restore {
        parent_fd
            .set_permissions(mode)
            .map_err(|e| TreeError::io(parent, e))?;
    }
    finish(layout, &dir, removed)
}

fn existing_dir(layout: &Layout, dir: &Path) -> Result<Option<PathBuf>> {
    let dir = layout.confine(dir)?;
    match std::fs::symlink_metadata(&dir) {
        Ok(m) if m.file_type().is_symlink() => return Err(TreeError::Escape(dir)),
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(TreeError::io(&dir, e)),
    }
    let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) else {
        return Err(TreeError::Invalid(format!(
            "cannot remove directory {}",
            dir.display()
        )));
    };
    let parent = if parent == layout.root() {
        parent.to_path_buf()
    } else {
        layout.confine_existing(parent)?
    };
    Ok(Some(parent.join(name)))
}

fn blocked_path(
    layout: &Layout,
    dir: &Path,
    error: &crate::confined::RemoveError,
) -> Result<PathBuf> {
    if error.parent {
        let parent = dir.parent().expect("a confined directory has a parent");
        if parent == layout.root() {
            Ok(parent.to_path_buf())
        } else {
            layout.confine(parent)
        }
    } else {
        layout.confine(&dir.join(&error.path))
    }
}

fn finish(
    layout: &Layout,
    dir: &Path,
    removed: std::result::Result<(), crate::confined::RemoveError>,
) -> Result<()> {
    match removed {
        Ok(()) => Ok(()),
        Err(e) if matches!(e.errno, rustix::io::Errno::ACCESS | rustix::io::Errno::PERM) => {
            let path = blocked_path(layout, dir, &e)?;
            let ranges = configured_ranges().map_err(|source| TreeError::Remove {
                path,
                uid: e.uid,
                detail: format!("{}; reading /etc/subuid: {source}", removal_error(&e)),
            })?;
            finish_with(layout, dir, Err(e), &ranges, podman_unshare)
        }
        Err(e) => Err(TreeError::io(dir, e.errno.into())),
    }
}

fn finish_with(
    layout: &Layout,
    dir: &Path,
    removed: std::result::Result<(), crate::confined::RemoveError>,
    ranges: &[UidRange],
    unshare: impl FnOnce(&Path) -> io::Result<()>,
) -> Result<()> {
    let e = match removed {
        Ok(()) => return Ok(()),
        Err(e) if matches!(e.errno, rustix::io::Errno::ACCESS | rustix::io::Errno::PERM) => e,
        Err(e) => return Err(TreeError::io(dir, e.errno.into())),
    };
    let dir = layout.confine(dir)?;
    let path = blocked_path(layout, &dir, &e)?;
    if !ranges.iter().any(|range| range.contains(e.uid)) {
        return Err(TreeError::Remove {
            path,
            uid: e.uid,
            detail: format!(
                "{}; uid is not in the current account's subordinate UID ranges",
                removal_error(&e)
            ),
        });
    }
    let Some(dir) = existing_dir(layout, &dir)? else {
        return Ok(());
    };
    unshare(&dir).map_err(|source| TreeError::Remove {
        path: path.clone(),
        uid: e.uid,
        detail: format!("{}; podman unshare: {source}", removal_error(&e)),
    })?;
    match std::fs::symlink_metadata(&dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Ok(_) => Err(TreeError::Remove {
            path,
            uid: e.uid,
            detail: "podman unshare returned success but the tree remains".into(),
        }),
        Err(source) => Err(TreeError::io(&dir, source)),
    }
}

fn removal_error(e: &crate::confined::RemoveError) -> String {
    io::Error::from(e.errno).to_string()
}

#[cfg(target_os = "linux")]
fn configured_ranges() -> io::Result<Vec<UidRange>> {
    let uid = unsafe { libc::geteuid() };
    let username = current_username(uid)?;
    read_ranges(Path::new("/etc/subuid"), uid, username.as_deref())
}

#[cfg(target_os = "linux")]
fn current_username(uid: u32) -> io::Result<Option<String>> {
    let mut len = 1024usize;
    loop {
        let mut buf = vec![0u8; len];
        let mut entry = unsafe { std::mem::zeroed::<libc::passwd>() };
        let mut result = std::ptr::null_mut();
        let rc = unsafe {
            libc::getpwuid_r(
                uid,
                &mut entry,
                buf.as_mut_ptr().cast(),
                buf.len(),
                &mut result,
            )
        };
        if rc == 0 {
            if result.is_null() || entry.pw_name.is_null() {
                return Ok(None);
            }
            let name = unsafe { std::ffi::CStr::from_ptr(entry.pw_name) };
            return Ok(Some(name.to_string_lossy().into_owned()));
        }
        if rc != libc::ERANGE {
            return Err(io::Error::from_raw_os_error(rc));
        }
        if len >= 1024 * 1024 {
            return Err(io::Error::other("passwd entry exceeds 1 MiB"));
        }
        len *= 2;
    }
}

#[cfg(not(target_os = "linux"))]
fn configured_ranges() -> io::Result<Vec<UidRange>> {
    Ok(Vec::new())
}

#[cfg(any(target_os = "linux", test))]
fn read_ranges(path: &Path, uid: u32, username: Option<&str>) -> io::Result<Vec<UidRange>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(parse_ranges(&text, uid, username)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

#[cfg(any(target_os = "linux", test))]
fn parse_ranges(text: &str, uid: u32, username: Option<&str>) -> Vec<UidRange> {
    let numeric = uid.to_string();
    text.lines()
        .filter_map(|line| {
            let line = line.split('#').next()?.trim();
            let mut fields = line.split(':');
            let owner = fields.next()?;
            if owner != numeric && Some(owner) != username {
                return None;
            }
            let start: u32 = fields.next()?.parse().ok()?;
            let len: u32 = fields.next()?.parse().ok()?;
            if fields.next().is_some() || len == 0 {
                return None;
            }
            start.checked_add(len - 1)?;
            Some(UidRange { start, len })
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn podman_unshare(dir: &Path) -> io::Result<()> {
    let out = Command::new("podman")
        .args([
            OsStr::new("unshare"),
            OsStr::new("rm"),
            OsStr::new("-rf"),
            OsStr::new("--"),
        ])
        .arg(dir)
        .output()?;
    if out.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "rm exited {:?}: {}",
            out.status.code(),
            single_line(&String::from_utf8_lossy(&out.stderr), 1024)
        )))
    }
}

#[cfg(not(target_os = "linux"))]
fn podman_unshare(_dir: &Path) -> io::Result<()> {
    Err(io::Error::other(
        "subordinate-UID removal requires Linux user namespaces",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::io::Errno;
    use std::cell::Cell;
    use std::os::unix::fs::PermissionsExt as _;

    fn blocked(_root: &Path, errno: Errno, uid: u32) -> crate::confined::RemoveError {
        crate::confined::RemoveError {
            errno,
            path: PathBuf::from("storage/overlay"),
            uid,
            parent: false,
        }
    }

    #[test]
    fn subuid_parsing_matches_names_numbers_ranges_and_bounds() {
        let text = r#"
            # comment
            seat:1000:10
            other:5000:10
            42:2000:20 # inline comment
            seat:3000:5
            seat:bad:5
            seat:4000:0
            seat:5000
            seat:6000:1:extra
            seat:4294967295:2
        "#;
        let ranges = parse_ranges(text, 42, Some("seat"));
        assert_eq!(
            ranges,
            [
                UidRange {
                    start: 1000,
                    len: 10
                },
                UidRange {
                    start: 2000,
                    len: 20
                },
                UidRange {
                    start: 3000,
                    len: 5
                },
            ]
        );
        assert!(ranges[0].contains(1000));
        assert!(ranges[0].contains(1009));
        assert!(!ranges[0].contains(999));
        assert!(!ranges[0].contains(1010));
        assert!(parse_ranges("4294967295:4294967295:1", 42, None).is_empty());
        assert_eq!(
            parse_ranges("seat:4294967295:1", 42, Some("seat")),
            [UidRange {
                start: u32::MAX,
                len: 1
            }]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reentrant_uid_lookup_is_consistent_across_threads() {
        let uid = unsafe { libc::geteuid() };
        let expected = current_username(uid).unwrap();
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..50 {
                        assert_eq!(current_username(uid).unwrap(), expected);
                    }
                });
            }
        });
    }

    #[test]
    fn missing_subuid_file_means_no_ranges() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(
            read_ranges(&root.path().join("missing"), 42, Some("seat")).unwrap(),
            []
        );
    }

    #[test]
    fn access_denials_from_subordinate_uids_retry_and_remove() {
        for errno in [Errno::ACCESS, Errno::PERM] {
            let temp = tempfile::tempdir().unwrap();
            let layout = Layout::new(temp.path()).unwrap();
            let dir = layout.root().join("tree");
            std::fs::create_dir_all(dir.join("storage/overlay")).unwrap();
            let outside = temp.path().join("outside");
            std::fs::create_dir(&outside).unwrap();
            std::fs::write(outside.join("kept"), "yes").unwrap();
            std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o500)).unwrap();
            std::os::unix::fs::symlink(&outside, dir.join("storage/link")).unwrap();
            let called = Cell::new(false);
            finish_with(
                &layout,
                &dir,
                Err(blocked(&dir, errno, 1100)),
                &[UidRange {
                    start: 1000,
                    len: 200,
                }],
                |root| {
                    called.set(true);
                    assert_eq!(root, dir);
                    std::fs::remove_dir_all(root)
                },
            )
            .unwrap();
            assert!(called.get());
            assert!(!dir.exists());
            assert_eq!(
                std::fs::read_to_string(outside.join("kept")).unwrap(),
                "yes"
            );
            assert_eq!(
                std::fs::metadata(&outside).unwrap().permissions().mode() & 0o777,
                0o500
            );
            std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
    }

    #[test]
    fn real_parent_denial_reports_parent_without_duplicating_the_root() {
        let temp = tempfile::tempdir().unwrap();
        let layout = Layout::new(temp.path().join("work")).unwrap();
        let parent = layout.root().join("seat");
        let dir = parent.join("tree");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o500)).unwrap();
        let err = remove_dir(&layout, &dir).unwrap_err();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).unwrap();
        let uid = std::os::unix::fs::MetadataExt::uid(&std::fs::metadata(&parent).unwrap());
        assert!(matches!(
            &err,
            TreeError::Remove { path, uid: actual, .. } if *path == parent && *actual == uid
        ));
        assert!(!err.to_string().contains("tree/tree"), "{err}");
        assert!(dir.exists());
    }

    #[test]
    fn symlinked_ancestor_and_work_root_are_not_removal_targets() {
        let temp = tempfile::tempdir().unwrap();
        let layout = Layout::new(temp.path().join("work")).unwrap();
        let outside = temp.path().join("outside");
        std::fs::create_dir_all(outside.join("seat/tree")).unwrap();
        std::fs::write(outside.join("seat/tree/kept"), "yes").unwrap();
        std::os::unix::fs::symlink(&outside, layout.root().join("seat-link")).unwrap();
        let escaped = layout.root().join("seat-link/seat/tree");
        assert!(matches!(
            remove_dir(&layout, &escaped),
            Err(TreeError::Escape(_))
        ));
        assert_eq!(
            std::fs::read_to_string(outside.join("seat/tree/kept")).unwrap(),
            "yes"
        );

        let err = finish_with(
            &layout,
            layout.root(),
            Err(blocked(layout.root(), Errno::ACCESS, 1100)),
            &[UidRange {
                start: 1000,
                len: 200,
            }],
            |_| panic!("work_root must not be passed to podman"),
        )
        .unwrap_err();
        assert!(matches!(err, TreeError::Escape(_)));
        assert!(layout.root().exists());
    }

    #[test]
    fn foreign_uid_fails_closed_with_exact_path_and_uid() {
        let temp = tempfile::tempdir().unwrap();
        let layout = Layout::new(temp.path()).unwrap();
        let dir = layout.root().join("tree");
        std::fs::create_dir_all(&dir).unwrap();
        let err = finish_with(
            &layout,
            &dir,
            Err(blocked(&dir, Errno::ACCESS, 55_000)),
            &[UidRange {
                start: 1000,
                len: 200,
            }],
            |_| panic!("foreign uid must not invoke podman"),
        )
        .unwrap_err();
        assert!(matches!(
            &err,
            TreeError::Remove { path, uid: 55_000, .. } if *path == dir.join("storage/overlay")
        ));
        assert!(err.to_string().contains("55000"), "{err}");
        assert!(dir.exists());
    }

    #[test]
    fn unavailable_and_failing_unshare_retain_path_and_uid() {
        for failure in [
            io::Error::new(io::ErrorKind::NotFound, "podman not found"),
            io::Error::other("rm exited Some(1): cannot unshare"),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let layout = Layout::new(temp.path()).unwrap();
            let dir = layout.root().join("tree");
            std::fs::create_dir_all(&dir).unwrap();
            let expected = failure.to_string();
            let err = finish_with(
                &layout,
                &dir,
                Err(blocked(&dir, Errno::PERM, 1100)),
                &[UidRange {
                    start: 1000,
                    len: 200,
                }],
                |_| Err(failure),
            )
            .unwrap_err();
            let text = err.to_string();
            assert!(
                text.contains(&dir.join("storage/overlay").display().to_string()),
                "{text}"
            );
            assert!(text.contains("1100"), "{text}");
            assert!(text.contains(&expected), "{text}");
            assert!(dir.exists());
        }
    }
}
