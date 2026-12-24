//! Directory entries that a power loss does not take back.
#[cfg(target_os = "linux")]
use rustix::fs::syncfs;
use rustix::fs::{Access, access};
use std::{
    fs::File,
    io::{ErrorKind, Result},
    os::unix::fs::MetadataExt as _,
    path::Path,
};

/// Put the entries of `dir` on the disk.
pub(crate) fn sync(dir: &Path) -> Result<()> {
    File::open(dir)?.sync_all()
}

/// Make `dir`, and put it on the disk with each directory above it on its file system. One
/// that is there already may have been made a moment ago, so it counts too. One where
/// this user can make entries but not read them, as some hosts have `/tmp`, cannot be synced
/// by itself: on Linux the whole file system is, elsewhere that is an error.
pub(crate) fn make_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let dir = dir.canonicalize()?;
    sync(&dir)?;
    let device = dir.metadata()?.dev();
    for above in dir.ancestors().skip(1) {
        if above.metadata()?.dev() != device {
            break;
        }
        match sync(above) {
            Err(e) if e.kind() == ErrorKind::PermissionDenied => {
                if may_write(access(above, Access::WRITE_OK | Access::EXEC_OK))? {
                    #[cfg(target_os = "linux")]
                    return Ok(syncfs(File::open(&dir)?)?);
                    #[cfg(not(target_os = "linux"))]
                    {
                        let text =
                            format!("{} needs read permission to be synced", above.display());
                        return Err(std::io::Error::new(e.kind(), text));
                    }
                }
            }
            synced => synced?,
        }
    }
    Ok(())
}

/// What `access` says, where only a denial is a no.
fn may_write(access: rustix::io::Result<()>) -> Result<bool> {
    use rustix::io::Errno;
    match access {
        Ok(()) => Ok(true),
        Err(Errno::ACCESS | Errno::PERM | Errno::ROFS) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs::Permissions, os::unix::fs::PermissionsExt as _};

    #[test]
    fn a_directory_is_made_with_those_above_it() {
        let place = tempfile::tempdir().unwrap();
        let dir = place.path().join("root/below/commands");
        for _ in 0..2 {
            make_dir(&dir).unwrap();
            assert!(dir.is_dir());
        }
        std::fs::write(dir.join("file"), "").unwrap();
        assert!(make_dir(&dir.join("file")).is_err());
    }

    #[test]
    fn only_a_denial_shows_that_this_user_cannot_write() {
        use rustix::io::Errno;
        assert!(may_write(Ok(())).unwrap());
        assert!(!may_write(Err(Errno::ACCESS)).unwrap());
        assert!(may_write(Err(Errno::IO)).is_err());
    }

    #[test]
    fn a_parent_that_cannot_be_read_does_not_go_unsynced() {
        let place = tempfile::tempdir().unwrap();
        let above = place.path().join("above");
        std::fs::create_dir(&above).unwrap();
        let make = |mode, name| {
            std::fs::set_permissions(&above, Permissions::from_mode(mode)).unwrap();
            let readable = File::open(&above).is_ok();
            let made = make_dir(&above.join(name)).is_ok();
            std::fs::set_permissions(&above, Permissions::from_mode(0o700)).unwrap();
            (made, readable)
        };
        // The second time the directory is there already.
        for _ in 0..2 {
            let (made, readable) = make(0o300, "dir");
            // Root reads it all the same.
            assert_eq!(made, readable || cfg!(target_os = "linux"));
        }
        assert!(make(0o100, "dir").0);
    }
}
