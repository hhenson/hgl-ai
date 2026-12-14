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
/// Never repair an existing unsafe directory: its contents cannot be trusted.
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
    let meta = dir.symlink_metadata()?;
    if !meta.is_dir() {
        return Err(io::Error::other("clones/.locks must be a real directory"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        // SAFETY: geteuid has no preconditions.
        if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o022 != 0 {
            return Err(io::Error::other(
                "clones/.locks must be owned by the bridge user and writable only by that user",
            ));
        }
    }
    Ok(dir)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    #[test]
    fn create_private_and_refuse_unsafe_existing_directories() {
        let root = tempfile::tempdir().unwrap();
        let dir = ensure(root.path()).unwrap();
        assert_eq!(dir.metadata().unwrap().permissions().mode() & 0o777, 0o700);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o775)).unwrap();
        assert!(ensure(root.path()).is_err());
        std::fs::remove_dir(&dir).unwrap();
        symlink(root.path(), dir).unwrap();
        assert!(ensure(root.path()).is_err());
    }
}
