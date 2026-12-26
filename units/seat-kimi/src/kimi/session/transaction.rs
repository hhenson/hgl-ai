//! Keep an incomplete import unavailable even when rollback itself fails.
//! The staged forgotten record doubles as the pending flag. Renaming it
//! into place commits the import in the same operation that clears the flag.
//!
//! A turn can write here and over the session files, so nothing in them may
//! wedge import or forget (#2801). The caller holds the binding.

use super::{TAG, id_ok, local, read, session_file, stage, write};
use std::{
    fs, io,
    os::unix::fs::{MetadataExt as _, PermissionsExt as _},
    path::Path,
};

const WORK: &str = ".hgl-import";
const PENDING: &str = "pending";

pub(super) fn check(dir: &Path) -> io::Result<()> {
    let work = local(dir, Path::new(WORK))?;
    if there(&work.join(PENDING))? {
        return Err(io::Error::other("incomplete session import, retry import"));
    }
    Ok(())
}

/// Whether anything has this name, without following a link.
fn there(path: &Path) -> io::Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Remove whatever a turn left at `path`, never through a link. A directory
/// may have lost its owner's permissions.
pub(super) fn remove(path: &Path) -> io::Result<()> {
    if !there(path)? {
        return Ok(());
    }
    if !path.symlink_metadata()?.is_dir() {
        return fs::remove_file(path);
    }
    match fs::remove_dir_all(path) {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            open_up(path)?;
            fs::remove_dir_all(path)
        }
        result => result,
    }
}

fn open_up(dir: &Path) -> io::Result<()> {
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            open_up(&entry.path())?;
        }
    }
    Ok(())
}

fn save(path: &Path, backup: &Path) -> io::Result<()> {
    if there(path)? && path.symlink_metadata()?.is_file() {
        return fs::rename(path, backup);
    }
    remove(path)?;
    write(&backup.with_extension("absent"), b"")
}

fn restore(path: &Path, backup: &Path) -> io::Result<()> {
    if there(&backup.with_extension("absent"))? {
        return remove(path);
    }
    if there(backup)? {
        remove(path)?;
        fs::rename(backup, path)?;
    }
    Ok(())
}

fn pending(work: &Path) -> io::Result<Option<String>> {
    for (name, needed) in [
        ("id", true),
        (PENDING, true),
        ("tag", false),
        ("data", false),
    ] {
        let file = work.join(name);
        if !there(&file)? {
            if needed {
                return Ok(None);
            }
            continue;
        }
        let meta = file.symlink_metadata()?;
        if !meta.is_file() {
            return Ok(None);
        }
        if meta.mode() & 0o600 != 0o600 {
            fs::set_permissions(&file, fs::Permissions::from_mode(0o600))?;
        }
    }
    match read(&work.join("id"), 128) {
        Ok(id) => Ok(String::from_utf8(id).ok().filter(|id| id_ok(id))),
        Err(e) if e.raw_os_error().is_none() => Ok(None),
        Err(e) => Err(e),
    }
}

pub(super) fn recover(dir: &Path) -> io::Result<()> {
    let work = dir.join(WORK);
    if there(&work)? && work.symlink_metadata()?.is_dir() {
        open_up(&work)?;
        if let Some(id) = pending(&work)? {
            restore(&session_file(dir, &id)?, &work.join("data"))?;
            restore(&dir.join(TAG), &work.join("tag"))?;
            remove(&work.join(PENDING))?;
        }
    }
    remove(&work)
}

pub(super) fn install(
    dir: &Path,
    id: &str,
    data: &[u8],
    encoded: &[u8],
    record: &[u8],
    commit: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let file = session_file(dir, id)?;
    let tag = dir.join(TAG);
    let staged_data = stage(&file, data)?;
    let staged_tag = stage(&tag, encoded)?;
    let work = dir.join(WORK);
    let tmp = tempfile::tempdir_in(dir)?;
    write(&tmp.path().join("id"), id.as_bytes())?;
    write(&tmp.path().join(PENDING), record)?;
    fs::rename(tmp.path(), &work)?;
    let _ = tmp.keep();

    let result = (|| {
        save(&file, &work.join("data"))?;
        staged_data.persist(&file)?;
        save(&tag, &work.join("tag"))?;
        staged_tag.persist(&tag)?;
        commit(&work.join(PENDING))
    })();
    if let Err(error) = result {
        recover(dir).map_err(|e| {
            io::Error::other(format!("{error}. Restoring prior session failed: {e}"))
        })?;
        return Err(error);
    }
    let _ = fs::remove_dir_all(work);
    Ok(())
}
