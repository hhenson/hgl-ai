//! Directory entries that a power loss does not take back.
use std::{fs::File, io::ErrorKind, io::Result, os::unix::fs::MetadataExt as _, path::Path};

/// Put the entries of `dir` on the disk.
pub(crate) fn sync(dir: &Path) -> Result<()> {
    File::open(dir)?.sync_all()
}

/// Make `dir`, and put it on the disk with each directory above it on its file system. One
/// that is there already may have been made a moment ago, so it counts too.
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
            // Not this user's to read, so it made nothing there.
            Err(e) if e.kind() == ErrorKind::PermissionDenied => {}
            synced => synced?,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
