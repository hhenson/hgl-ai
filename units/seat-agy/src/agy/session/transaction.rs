//! Keep an incomplete import unavailable even when rollback itself fails.
//! The staged forgotten record doubles as the pending flag. Renaming it
//! into place commits the import in the same operation that clears the flag.
//!
//! A turn can write here and over the session files, so nothing in them may
//! wedge import or forget (#2801). The caller holds the binding.
use super::{DB, PB, TAG, conversation_as, form_of, id_ok, local, read, stage, write};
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

// A saved file is consumed only by a successful rename. No backup and no
// absence record means this step was never reached or already restored.
// Anything but a regular file is a turn's, and no session to restore.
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

/// The conversation of a pending record, and the form of its file. `None`: import never writes one like
/// this, so a turn did, and there is nothing to restore. A read that fails
/// says neither, and the record stays.
fn pending(work: &Path) -> io::Result<Option<(String, &'static str)>> {
    for (name, needed) in [
        ("id", true),
        (PENDING, true),
        ("data", false),
        ("tag", false),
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
        // A genuine file can have lost its owner's permissions, and the
        // session restored from it has to be readable.
        if meta.mode() & 0o600 != 0o600 {
            fs::set_permissions(&file, fs::Permissions::from_mode(0o600))?;
        }
    }
    match read(&work.join("id"), 128) {
        // The bare id is a message file's, as in a record of an earlier version.
        Ok(name) => Ok(String::from_utf8(name).ok().and_then(|name| {
            let (id, form) = match name.strip_suffix(".db") {
                Some(id) => (id, DB),
                None => (name.as_str(), PB),
            };
            id_ok(id).then(|| (id.to_owned(), form))
        })),
        // No error of the system: its size or links, which import would not
        // have written.
        Err(e) if e.raw_os_error().is_none() => Ok(None),
        Err(e) => Err(e),
    }
}

/// Restore the prior session and drop the record. A genuine record stays
/// until its restore succeeds. Recovery accepts only a conversation id from the
/// binding. It never uses a saved path or publishes a saved record outside
/// this turn-writable home.
pub(super) fn recover(dir: &Path) -> io::Result<()> {
    let work = dir.join(WORK);
    if there(&work)? && work.symlink_metadata()?.is_dir() {
        open_up(&work)?;
        if let Some((id, form)) = pending(&work)? {
            restore(&conversation_as(dir, &id, form)?, &work.join("data"))?;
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
    let form = form_of(data);
    // The database would hide a message file that is imported beside it.
    if form == PB && there(&conversation_as(dir, id, DB)?)? {
        return Err(io::Error::other("this conversation is a database here"));
    }
    let file = conversation_as(dir, id, form)?;
    let tag = dir.join(TAG);
    let staged_data = stage(&file, data)?;
    let staged_tag = stage(&tag, encoded)?;
    let work = dir.join(WORK);
    let tmp = tempfile::tempdir_in(dir)?;
    let name = if form == DB {
        format!("{id}.db")
    } else {
        id.to_owned()
    };
    write(&tmp.path().join("id"), name.as_bytes())?;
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
    // The commit removed PENDING. A later import can finish cleanup.
    let _ = fs::remove_dir_all(work);
    Ok(())
}
