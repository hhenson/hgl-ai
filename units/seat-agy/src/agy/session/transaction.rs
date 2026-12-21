//! Keep an incomplete import unavailable even when rollback itself fails.
//! The staged forgotten record doubles as the pending flag. Renaming it
//! into place commits the import in the same operation that clears the flag.
use super::{MAX_BUNDLE, MAX_TAG, TAG, conversation, local, open_session_file, read, stage, write};
use std::{fs, io, os::unix::fs::OpenOptionsExt, path::Path};

const WORK: &str = ".hgl-import";
const PENDING: &str = "pending";

// Serialize recovery with other imports and forget. A retry must never
// roll back another import that is still in progress.
pub(super) fn lock_and_recover(dir: &Path) -> io::Result<fs::File> {
    let lock = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(dir)?;
    lock.try_lock()?;
    recover(dir)?;
    Ok(lock)
}

pub(super) fn check(dir: &Path) -> io::Result<()> {
    let work = local(dir, Path::new(WORK))?;
    match work.join(PENDING).symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
        Ok(_) => Err(io::Error::other("incomplete session import, retry import")),
    }
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

// A saved file is consumed only by a successful rename. No backup and no
// absence record means this step was never reached or already restored.
fn save(path: &Path, backup: &Path, max: u64) -> io::Result<()> {
    match open_session_file(path, max) {
        Ok(_) => fs::rename(path, backup),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            write(&backup.with_extension("absent"), b"")
        }
        Err(e) => Err(e),
    }
}

fn restore(path: &Path, backup: &Path, max: u64) -> io::Result<()> {
    if backup.with_extension("absent").try_exists()? {
        return remove_if_present(path);
    }
    match open_session_file(backup, max) {
        Ok(_) => fs::rename(backup, path),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

// Recovery accepts only a conversation id from the binding. It never uses
// a saved path or publishes a saved record outside this turn-writable home.
fn recover(dir: &Path) -> io::Result<()> {
    let work = local(dir, Path::new(WORK))?;
    if !work.try_exists()? {
        return Ok(());
    }
    let flag = local(&work, Path::new(PENDING))?;
    if flag.try_exists()? {
        let id = String::from_utf8(read(&work.join("id"), 128)?).map_err(io::Error::other)?;
        let file = conversation(dir, &id)?;
        restore(&file, &work.join("data"), MAX_BUNDLE)?;
        restore(&dir.join(TAG), &work.join("tag"), MAX_TAG)?;
        fs::remove_file(flag)?;
    }
    fs::remove_dir_all(work)
}

pub(super) fn install(
    dir: &Path,
    id: &str,
    data: &[u8],
    encoded: &[u8],
    record: &[u8],
    commit: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let file = conversation(dir, id)?;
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
        save(&file, &work.join("data"), MAX_BUNDLE)?;
        staged_data.persist(&file)?;
        save(&tag, &work.join("tag"), MAX_TAG)?;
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
