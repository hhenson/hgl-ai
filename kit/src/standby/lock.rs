//! An exclusive lock on a file: `flock` on Unix, `LockFileEx` on Windows, as the units'
//! own locks take it, so an old and a new process exclude each other. It goes with the
//! process, also in a crash. The file stays.

use std::fs::{File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};

/// Held until it is dropped.
#[must_use]
pub struct FileLock {
    file: File,
    _parent: Parent,
}

/// On Windows the file's directory stays open, so that nobody replaces it.
#[cfg(windows)]
type Parent = crate::windows::Directory;
#[cfg(not(windows))]
struct Parent;

impl Drop for FileLock {
    fn drop(&mut self) {
        // A child that another thread forks has a copy of the descriptor until `exec`, and
        // Windows may unlock a closed file late: closing it alone is not enough.
        let _ = self.file.unlock();
    }
}

impl FileLock {
    /// Take it. `None`: another process has it, or another `FileLock` of this one.
    pub fn try_lock(path: &Path) -> io::Result<Option<FileLock>> {
        Self::open(path, true)?.try_take()
    }

    /// Wait for it, on a thread of its own: that does not hold up the end of the program,
    /// as a blocking task of the runtime would. If nobody waits any longer, the thread lets
    /// the lock go.
    pub async fn wait(path: PathBuf) -> io::Result<FileLock> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name("lock".into())
            .spawn(move || drop(tx.send(Self::open(&path, true).and_then(Opened::take))))?;
        rx.await.map_err(io::Error::other)?
    }

    /// Whether nobody has it. It makes no file. For the moment of the look it has the lock
    /// itself, so a [`Self::try_lock`] just then finds it taken.
    pub fn is_free(path: &Path) -> io::Result<bool> {
        match Self::open(path, false) {
            Ok(opened) => Ok(opened.try_take()?.is_some()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
            Err(e) => Err(e),
        }
    }

    #[cfg(not(windows))]
    fn open(path: &Path, create: bool) -> io::Result<Opened> {
        if create && let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let file = std::fs::OpenOptions::new()
            .create(create)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)?;
        Ok(Opened(file, Parent))
    }

    #[cfg(windows)]
    fn open(path: &Path, create: bool) -> io::Result<Opened> {
        let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "no path of a lock");
        let parent = Parent::open(path.parent().ok_or_else(invalid)?, create)?;
        let name = path.file_name().and_then(|n| n.to_str());
        let file = parent.lock_file(name.ok_or_else(invalid)?, create)?;
        Ok(Opened(file, parent))
    }
}

/// The file, not locked yet.
struct Opened(File, Parent);

impl Opened {
    fn try_take(self) -> io::Result<Option<FileLock>> {
        match self.0.try_lock() {
            Ok(()) => Ok(Some(self.held())),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(e)) => Err(e),
        }
    }

    fn take(self) -> io::Result<FileLock> {
        loop {
            match self.0.lock() {
                Ok(()) => return Ok(self.held()),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }

    fn held(self) -> FileLock {
        FileLock {
            file: self.0,
            _parent: self.1,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::hub_process::OwnedDir;

    #[test]
    fn one_has_it_until_it_is_dropped() {
        let dir = OwnedDir::new("kit-lock").unwrap();
        let path = dir.path().join("of/worker.lock");
        let first = FileLock::try_lock(&path).unwrap().expect("free");
        assert!(FileLock::try_lock(&path).unwrap().is_none());
        // What a child forked by another thread has until `exec`.
        let _copy = first.file.try_clone().unwrap();
        drop(first);
        assert!(FileLock::try_lock(&path).unwrap().is_some());
    }

    #[test]
    fn a_look_makes_no_file_and_keeps_no_lock() {
        let dir = OwnedDir::new("kit-lock").unwrap();
        let path = dir.path().join("of/worker.lock");
        assert!(FileLock::is_free(&path).unwrap());
        assert!(!dir.path().join("of").exists());
        let held = FileLock::try_lock(&path).unwrap().expect("free");
        assert!(!FileLock::is_free(&path).unwrap());
        drop(held);
        assert!(FileLock::is_free(&path).unwrap());
        assert!(FileLock::try_lock(&path).unwrap().is_some());
    }

    #[tokio::test]
    async fn a_wait_that_is_given_up_keeps_nothing() {
        let dir = OwnedDir::new("kit-lock").unwrap();
        let path = dir.path().join("worker.lock");
        let held = FileLock::try_lock(&path).unwrap().expect("free");
        let mut given_up = Box::pin(FileLock::wait(path.clone()));
        assert!(futures::poll!(&mut given_up).is_pending());
        drop(given_up);
        let mut waits = Box::pin(FileLock::wait(path.clone()));
        assert!(futures::poll!(&mut waits).is_pending());
        drop(held);
        let _held = waits.await.unwrap();
        assert!(FileLock::try_lock(&path).unwrap().is_none());
    }

    /// The bridge and the builder before this call `flock` themselves.
    #[cfg(unix)]
    #[test]
    fn it_excludes_a_process_that_calls_flock() {
        use std::os::fd::AsRawFd as _;
        let dir = OwnedDir::new("kit-lock").unwrap();
        let path = dir.path().join("builder.lock");
        let old = File::create(&path).unwrap();
        let take = || {
            // SAFETY: a valid descriptor, open until the end of the test.
            unsafe { libc::flock(old.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
        };
        assert!(take());
        assert!(FileLock::try_lock(&path).unwrap().is_none());
        old.unlock().unwrap();
        let _new = FileLock::try_lock(&path).unwrap().expect("free");
        assert!(!take());
    }
}
