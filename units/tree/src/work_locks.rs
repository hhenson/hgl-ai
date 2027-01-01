//! The shared directory for host-local clone, registry and turn locks.

use std::io;
use std::path::{Path, PathBuf};

pub fn path(work_root: &Path) -> PathBuf {
    work_root.join("clones/.locks")
}

/// Clone locks also use this directory. Reserve the digest format, including
/// case variants on case-insensitive filesystems.
pub fn is_turn_lock(name: &str) -> bool {
    name.to_ascii_lowercase()
        .strip_prefix("turn-")
        .and_then(|s| s.strip_suffix(".lock"))
        .is_some_and(|hash| hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Darwin extended ACLs can grant write access independently of the mode.
#[cfg(target_os = "macos")]
fn reject_acl(handle: &std::fs::File, dir: &Path) -> io::Result<()> {
    if hgl_ai_kit::acl::has_extended(handle)? {
        return Err(io::Error::other(format!(
            "{} has an extended ACL",
            dir.display()
        )));
    }
    Ok(())
}

/// Check and change the same directory, never the target of a link.
#[cfg(unix)]
fn protect(dir: &Path, mode: impl Fn(u32) -> u32) -> io::Result<()> {
    use std::os::unix::fs::{
        DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _,
    };
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(mode(0o777))
        .create(dir)?;
    let handle = std::fs::File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(dir)?;
    let meta = handle.metadata()?;
    // SAFETY: geteuid has no preconditions.
    if meta.uid() != unsafe { libc::geteuid() } {
        return Err(io::Error::other(format!(
            "{} must be owned by the current user",
            dir.display()
        )));
    }
    #[cfg(target_os = "macos")]
    reject_acl(&handle, dir)?;
    let current = meta.mode() & 0o7777;
    let wanted = mode(current);
    if current != wanted {
        handle.set_permissions(std::fs::Permissions::from_mode(wanted))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn protect(dir: &Path, _mode: impl Fn(u32) -> u32) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    if !dir.symlink_metadata()?.is_dir() {
        return Err(io::Error::other(format!(
            "{} must be a real directory",
            dir.display()
        )));
    }
    Ok(())
}

/// Every creator uses the same permissions, including commands run before bridge startup.
/// Upgrade an existing directory in place, preserving all open lock files.
pub fn ensure(work_root: &Path) -> io::Result<PathBuf> {
    // Protect the name .locks before using it. Keep existing clone access for readers.
    protect(&work_root.join("clones"), |mode| mode & !0o022)?;
    let dir = path(work_root);
    protect(&dir, |_| 0o700)?;
    Ok(dir)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    #[test]
    fn create_private_and_refuse_a_link() {
        let root = tempfile::tempdir().unwrap();
        let dir = ensure(root.path()).unwrap();
        assert_eq!(dir.metadata().unwrap().permissions().mode() & 0o777, 0o700);
        std::fs::remove_dir(&dir).unwrap();
        symlink(root.path(), dir).unwrap();
        assert!(ensure(root.path()).is_err());
    }

    #[test]
    fn protect_the_parent_before_using_the_lock_directory() {
        let root = tempfile::tempdir().unwrap();
        let clones = root.path().join("clones");
        let outside = tempfile::tempdir().unwrap();
        symlink(outside.path(), &clones).unwrap();
        assert!(ensure(root.path()).is_err());
        assert!(!outside.path().join(".locks").exists());
        std::fs::remove_file(&clones).unwrap();
        std::fs::create_dir(&clones).unwrap();
        for (initial, expected) in [(0o777, 0o755), (0o775, 0o755), (0o750, 0o750)] {
            std::fs::set_permissions(&clones, std::fs::Permissions::from_mode(initial)).unwrap();
            ensure(root.path()).unwrap();
            assert_eq!(
                clones.metadata().unwrap().permissions().mode() & 0o777,
                expected
            );
        }
    }

    #[test]
    fn tighten_an_owned_0775_directory_without_replacing_its_locks() {
        let root = tempfile::tempdir().unwrap();
        let dir = path(root.path());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o775)).unwrap();
        let path = dir.join("registry-a.lock");
        let held = std::fs::File::create(&path).unwrap();
        held.try_lock().unwrap();
        assert_eq!(ensure(root.path()).unwrap(), dir);
        assert_eq!(dir.metadata().unwrap().permissions().mode() & 0o7777, 0o700);
        assert!(matches!(
            std::fs::File::open(path).unwrap().try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
    }
}

crate::integration_items!("src_work_locks.rs");
