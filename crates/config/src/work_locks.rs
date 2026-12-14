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

/// Every creator uses the same permissions, including commands run before bridge startup.
/// Upgrade an existing directory in place, preserving all open lock files.
pub fn ensure(work_root: &Path) -> io::Result<PathBuf> {
    let clones = work_root.join("clones");
    std::fs::create_dir_all(&clones)?;
    if !clones.symlink_metadata()?.is_dir() {
        return Err(io::Error::other("clones must be a real directory"));
    }
    let dir = path(work_root);
    let mut create = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        create.mode(0o700);
    }
    if let Err(e) = create.create(&dir)
        && e.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(e);
    }
    #[cfg(not(unix))]
    if !dir.symlink_metadata()?.is_dir() {
        return Err(io::Error::other("clones/.locks must be a real directory"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
        // Check and change the same directory, never the target of a link.
        let handle = std::fs::File::options()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&dir)?;
        let meta = handle.metadata()?;
        // SAFETY: geteuid has no preconditions.
        if meta.uid() != unsafe { libc::geteuid() } {
            return Err(io::Error::other(
                "clones/.locks must be owned by the current user",
            ));
        }
        if meta.mode() & 0o7777 != 0o700 {
            handle.set_permissions(std::fs::Permissions::from_mode(0o700))?;
        }
    }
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
