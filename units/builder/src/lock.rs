//! Exclusive `flock` locks on files: one builder taking a label's jobs on a host, one
//! git operation at a time on a shared clone, a run or a cache slot held by the process
//! using it (hgl-ai#1122). Released when dropped, by an explicit
//! `LOCK_UN`: a `flock` belongs to the open file description, and a child forked by
//! any thread holds a copy of it until `exec`, so closing the file alone does not
//! release it then.

use std::os::unix::io::AsRawFd;
use std::path::Path;

pub struct FileLock(std::fs::File);

impl Drop for FileLock {
    fn drop(&mut self) {
        // SAFETY: a valid descriptor. Unlocks the description, whoever else holds a copy.
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

fn open(path: &Path) -> std::io::Result<std::fs::File> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
}

pub(crate) fn open_existing(path: &Path) -> std::io::Result<Option<std::fs::File>> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path);
    match file {
        Ok(f) => Ok(Some(f)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Whether `f` has its lock now.
fn try_flock(f: &std::fs::File) -> std::io::Result<bool> {
    try_flock_as(f, libc::LOCK_EX)
}

fn try_flock_as(f: &std::fs::File, kind: libc::c_int) -> std::io::Result<bool> {
    // SAFETY: a valid descriptor.
    if unsafe { libc::flock(f.as_raw_fd(), kind | libc::LOCK_NB) } == 0 {
        return Ok(true);
    }
    let e = std::io::Error::last_os_error();
    if e.raw_os_error() == Some(libc::EWOULDBLOCK) {
        Ok(false)
    } else {
        Err(e)
    }
}

impl FileLock {
    /// [`FileLock::try_lock`] on `file`, which the caller opened. Without the lock it is
    /// there for the next try.
    pub(crate) fn try_file(file: &mut Option<std::fs::File>) -> std::io::Result<Option<FileLock>> {
        let held = file.as_ref().map(try_flock).transpose()? == Some(true);
        Ok(file.take_if(|_| held).map(FileLock))
    }

    /// Take it, or `None` when another process (or handle) holds it.
    pub fn try_lock(path: &Path) -> std::io::Result<Option<FileLock>> {
        let f = open(path)?;
        Ok(try_flock(&f)?.then(|| FileLock(f)))
    }

    /// [`FileLock::try_lock`] on a file that exists: `None` also when there is none. A
    /// file listed a moment ago and removed since is not made again.
    pub fn try_lock_existing(path: &Path) -> std::io::Result<Option<FileLock>> {
        Self::try_existing(path, libc::LOCK_EX)
    }

    /// The same for a shared hold, which only an exclusive one refuses.
    pub(crate) fn try_shared_existing(path: &Path) -> std::io::Result<Option<FileLock>> {
        Self::try_existing(path, libc::LOCK_SH)
    }

    fn try_existing(path: &Path, kind: libc::c_int) -> std::io::Result<Option<FileLock>> {
        let Some(f) = open_existing(path)? else {
            return Ok(None);
        };
        Ok(try_flock_as(&f, kind)?.then(|| FileLock(f)))
    }

    /// Let the lock go and keep the file open.
    pub(crate) fn into_file(self) -> std::io::Result<std::fs::File> {
        self.0.try_clone()
    }

    /// Another descriptor of the same open file, as a forked child has.
    #[cfg(test)]
    pub(crate) fn copy(&self) -> std::fs::File {
        self.0.try_clone().unwrap()
    }

    /// Replace the locked file's contents (what other processes read beside the lock).
    pub fn rewrite(&self, bytes: &[u8]) -> std::io::Result<()> {
        use std::io::{Seek, Write};
        let mut f = &self.0;
        f.set_len(0)?;
        f.seek(std::io::SeekFrom::Start(0))?;
        f.write_all(bytes)
    }

    /// Read a bounded value from the same file descriptor that holds the lock.
    pub(crate) fn read(&self, limit: u64) -> std::io::Result<String> {
        use std::io::{Read, Seek, SeekFrom};
        let mut file = &self.0;
        file.seek(SeekFrom::Start(0))?;
        let mut text = String::new();
        file.take(limit).read_to_string(&mut text)?;
        Ok(text)
    }

    /// Whether `path` still names the locked file: another process may have removed a
    /// stale lock file and created a new one there since it was opened.
    pub fn is_at(&self, path: &Path) -> bool {
        use std::os::unix::fs::MetadataExt;
        match (self.0.metadata(), std::fs::metadata(path)) {
            (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
            _ => false,
        }
    }

    /// A shared hold, waited for: any number of processes hold it at once, and an
    /// exclusive [`FileLock::try_lock_existing`] fails while one does.
    pub fn shared(path: &Path) -> std::io::Result<FileLock> {
        let f = open(path)?;
        loop {
            // SAFETY: a valid descriptor.
            if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_SH) } == 0 {
                return Ok(FileLock(f));
            }
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() != Some(libc::EINTR) {
                return Err(e);
            }
        }
    }

    /// [`FileLock::lock`] for a file that others remove when nobody holds it: `path` names
    /// the locked file at the return.
    pub fn lock_file(path: &Path) -> std::io::Result<FileLock> {
        lock_named(path, Self::lock)
    }

    /// Wait for it.
    pub fn lock(path: &Path) -> std::io::Result<FileLock> {
        Self::lock_open(open(path)?)
    }

    /// Hold the wait guard only if the first attempt found contention.
    pub(crate) fn lock_waiting<G>(
        path: &Path,
        waiting: impl FnOnce() -> G,
    ) -> std::io::Result<FileLock> {
        let f = open(path)?;
        if try_flock(&f)? {
            return Ok(FileLock(f));
        }
        let _wait = waiting();
        Self::lock_open(f)
    }

    /// Wait for the lock on a file that the caller opened.
    pub(crate) fn lock_open(f: std::fs::File) -> std::io::Result<FileLock> {
        loop {
            // SAFETY: a valid descriptor.
            if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } == 0 {
                return Ok(FileLock(f));
            }
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() != Some(libc::EINTR) {
                return Err(e);
            }
        }
    }

    /// [`FileLock::lock`] on a file that exists. `None`: there is none.
    pub(crate) fn lock_existing(path: &Path) -> std::io::Result<Option<FileLock>> {
        match open_existing(path)? {
            Some(f) => Self::lock_open(f).map(Some),
            None => Ok(None),
        }
    }
}

/// `work` on a thread of its own, which does not hold up the end of the program as a
/// blocking task of the runtime would. If nobody waits any longer its result is dropped,
/// and so is a lock in it.
pub(crate) async fn apart<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> std::io::Result<T> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("lock".into())
        .spawn(move || drop(tx.send(work())))?;
    rx.await.map_err(std::io::Error::other)
}

/// Take the lock on `path` with `lock` until `path` names the locked file: another process
/// can have locked and removed the file between its creation and the lock.
pub(crate) fn lock_named(
    path: &Path,
    mut lock: impl FnMut(&Path) -> std::io::Result<FileLock>,
) -> std::io::Result<FileLock> {
    loop {
        let held = lock(path)?;
        if held.is_at(path) {
            return Ok(held);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// hgl-ai#3179: a sweep removes the file before its maker has the lock.
    #[test]
    fn a_file_that_was_removed_before_the_lock_is_made_again() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("marker");
        let mut tries = 0;
        let held = lock_named(&p, |path| {
            let held = FileLock::lock(path)?;
            tries += 1;
            if tries == 1 {
                std::fs::remove_file(path)?;
            }
            Ok(held)
        });
        assert_eq!(tries, 2);
        assert!(held.unwrap().is_at(&p));
        assert!(FileLock::lock_file(&p).unwrap().is_at(&p));
    }

    #[test]
    fn exclusive() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("x/a.lock");
        let a = FileLock::try_lock(&p).unwrap().unwrap();
        assert!(FileLock::try_lock(&p).unwrap().is_none());
        drop(a);
        assert!(FileLock::try_lock(&p).unwrap().is_some());
        let _b = FileLock::lock(&p).unwrap();
    }

    /// A copy of the descriptor (what a child forked by another thread holds until
    /// `exec`) does not keep the lock past the drop.
    #[test]
    fn released_despite_a_copy() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a.lock");
        let a = FileLock::try_lock(&p).unwrap().unwrap();
        // SAFETY: a valid descriptor; the copy is closed below.
        let copy = unsafe { libc::dup(a.0.as_raw_fd()) };
        assert!(copy >= 0);
        drop(a);
        let taken = FileLock::try_lock(&p).unwrap().is_some();
        // SAFETY: the copy made above.
        unsafe { libc::close(copy) };
        assert!(taken);
    }
}
