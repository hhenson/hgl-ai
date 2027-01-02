//! File locks between builders on one host: one git operation at a time on a shared clone,
//! a cache slot or checkout marker held by the process using it (hgl-ai#1122). Exclusive locks
//! delegate to [`hgl_ai_kit::standby::lock::Lock`]; `builder.lock` itself is held by
//! [`hgl_ai_kit::standby::post`].

use hgl_ai_kit::standby::lock::Lock;
use std::fs::{File, TryLockError};
use std::io;
use std::path::Path;

/// A shared hold (`LOCK_SH`); exclusive locks use the kit's [`Lock`].
struct SharedLock(File);

impl Drop for SharedLock {
    fn drop(&mut self) {
        // Explicit unlock even if a child forked by another thread still holds the descriptor.
        let _ = self.0.unlock();
    }
}

enum Held {
    Exclusive(Lock),
    Shared(SharedLock),
}

impl Held {
    fn file(&self) -> &File {
        match self {
            Self::Exclusive(lock) => lock.file(),
            Self::Shared(lock) => &lock.0,
        }
    }
}

pub struct FileLock(Held);

fn open(path: &Path) -> io::Result<File> {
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

fn open_existing(path: &Path) -> io::Result<Option<File>> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path);
    match file {
        Ok(f) => Ok(Some(f)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn acquire_shared(file: File, wait: bool) -> io::Result<Option<SharedLock>> {
    loop {
        let res = if wait {
            file.lock_shared().map_err(TryLockError::Error)
        } else {
            file.try_lock_shared()
        };
        match res {
            Ok(()) => return Ok(Some(SharedLock(file))),
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Error(e)) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(TryLockError::Error(e)) => return Err(e),
        }
    }
}

impl FileLock {
    /// [`FileLock::try_lock`] on `file`, which the caller opened. Without the lock it is
    /// there for the next try.
    pub(crate) fn try_file(file: &mut Option<File>) -> io::Result<Option<FileLock>> {
        let Some(f) = file.as_ref() else {
            return Ok(None);
        };
        let Some(lock) = Lock::acquire(f.try_clone()?, false)? else {
            return Ok(None);
        };
        *file = None;
        Ok(Some(FileLock(Held::Exclusive(lock))))
    }

    /// Take it, or `None` when another process (or handle) holds it.
    pub fn try_lock(path: &Path) -> io::Result<Option<FileLock>> {
        Ok(Lock::acquire(open(path)?, false)?.map(|lock| FileLock(Held::Exclusive(lock))))
    }

    /// [`FileLock::try_lock`] on a file that exists: `None` also when there is none. A
    /// file listed a moment ago and removed since is not made again.
    pub fn try_lock_existing(path: &Path) -> io::Result<Option<FileLock>> {
        let Some(f) = open_existing(path)? else {
            return Ok(None);
        };
        Ok(Lock::acquire(f, false)?.map(|lock| FileLock(Held::Exclusive(lock))))
    }

    /// The same for a shared hold, which only an exclusive one refuses.
    pub(crate) fn try_shared_existing(path: &Path) -> io::Result<Option<FileLock>> {
        let Some(f) = open_existing(path)? else {
            return Ok(None);
        };
        Ok(acquire_shared(f, false)?.map(|lock| FileLock(Held::Shared(lock))))
    }

    /// Another descriptor of the same open file, as a forked child has.
    #[cfg(test)]
    pub(crate) fn copy(&self) -> File {
        self.0.file().try_clone().unwrap()
    }

    /// Replace the locked file's contents (what other processes read beside the lock).
    pub fn rewrite(&self, bytes: &[u8]) -> io::Result<()> {
        use std::io::{Seek, Write};
        let mut f = self.0.file();
        f.set_len(0)?;
        f.seek(std::io::SeekFrom::Start(0))?;
        f.write_all(bytes)
    }

    /// Read a bounded value from the same file descriptor that holds the lock.
    pub(crate) fn read(&self, limit: u64) -> io::Result<String> {
        use std::io::{Read, Seek, SeekFrom};
        let mut file = self.0.file();
        file.seek(SeekFrom::Start(0))?;
        let mut text = String::new();
        file.take(limit).read_to_string(&mut text)?;
        Ok(text)
    }

    /// Whether `path` still names the locked file: another process may have removed a
    /// stale lock file and created a new one there since it was opened.
    pub fn is_at(&self, path: &Path) -> bool {
        use std::os::unix::fs::MetadataExt;
        match (self.0.file().metadata(), std::fs::metadata(path)) {
            (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
            _ => false,
        }
    }

    /// A shared hold, waited for: any number of processes hold it at once, and an
    /// exclusive [`FileLock::try_lock_existing`] fails while one does.
    pub fn shared(path: &Path) -> io::Result<FileLock> {
        let lock = acquire_shared(open(path)?, true)?.expect("waited for");
        Ok(FileLock(Held::Shared(lock)))
    }

    /// [`FileLock::lock`] for a file that others remove when nobody holds it: `path` names
    /// the locked file at the return.
    pub fn lock_file(path: &Path) -> io::Result<FileLock> {
        lock_named(path, Self::lock)
    }

    /// Wait for it.
    pub fn lock(path: &Path) -> io::Result<FileLock> {
        Self::lock_open(open(path)?)
    }

    /// Hold the wait guard only if the first attempt found contention.
    pub(crate) fn lock_waiting<G>(
        path: &Path,
        waiting: impl FnOnce() -> G,
    ) -> io::Result<FileLock> {
        let f = open(path)?;
        if let Some(lock) = Lock::acquire(f.try_clone()?, false)? {
            return Ok(FileLock(Held::Exclusive(lock)));
        }
        let _wait = waiting();
        Self::lock_open(f)
    }

    /// Wait for the lock on a file that the caller opened.
    pub(crate) fn lock_open(f: File) -> io::Result<FileLock> {
        let lock = Lock::acquire(f, true)?.expect("waited for");
        Ok(FileLock(Held::Exclusive(lock)))
    }

    /// [`FileLock::lock`] on a file that exists. `None`: there is none.
    pub(crate) fn lock_existing(path: &Path) -> io::Result<Option<FileLock>> {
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
) -> io::Result<T> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("lock".into())
        .spawn(move || drop(tx.send(work())))?;
    rx.await.map_err(io::Error::other)
}

/// Take the lock on `path` with `lock` until `path` names the locked file: another process
/// can have locked and removed the file between its creation and the lock.
pub(crate) fn lock_named(
    path: &Path,
    mut lock: impl FnMut(&Path) -> io::Result<FileLock>,
) -> io::Result<FileLock> {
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
        let _copy = a.copy();
        drop(a);
        assert!(FileLock::try_lock(&p).unwrap().is_some());
    }
}
