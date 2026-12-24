//! Directory entries that a power loss does not take back.
use rustix::fs::{Access, access};
use std::{
    fs::File,
    io::{Error, ErrorKind, Result},
    os::unix::fs::MetadataExt as _,
    path::Path,
};

/// Put the entries of `dir` on the disk.
pub(crate) fn sync(dir: &Path) -> Result<()> {
    File::open(dir)?.sync_all()
}

/// Make `dir`, and put it on the disk with each directory above it on its file system. One
/// that is there already may have been made a moment ago, so it counts too. An error if one
/// of them cannot be synced though this user can make entries in it.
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
                if access(above, Access::WRITE_OK | Access::EXEC_OK).is_ok() {
                    let text = format!("{} needs read permission to be synced", above.display());
                    return Err(Error::new(e.kind(), text));
                }
            }
            synced => synced?,
        }
    }
    Ok(())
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
    fn a_directory_that_cannot_be_synced_is_refused_where_this_user_can_write() {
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
            assert_eq!(made, readable);
        }
        assert!(make(0o100, "dir").0);
    }
}
