//! Exclusive and shared file locks for tester state that needs more than
//! [`hgl_ai_kit::standby::FileLock`]: pool ledgers (`rewrite`, `is_at`), launch records
//! (`try_dir`, `try_file`, `insist`), task fences (`is_at`, `try_lock_existing`), and
//! shared locks (`tester.lock`, `.launch-<id>`). Exclusive locking delegates to
//! [`hgl_ai_kit::standby::lock::Lock`].

use std::fs::{File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};

use hgl_ai_kit::standby::lock::Lock;

enum Held {
    Exclusive(Lock),
    /// Shared or caller-locked open file; explicitly unlocked on drop so a child forked by
    /// another thread does not keep the lock past drop.
    Open(File),
}

impl Drop for Held {
    fn drop(&mut self) {
        if let Self::Open(file) = self {
            let _ = file.unlock();
        }
    }
}

impl Held {
    fn file(&self) -> &File {
        match self {
            Self::Exclusive(lock) => lock.file(),
            Self::Open(file) => file,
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

impl FileLock {
    /// Take it, or `None` when another process (or handle) holds it.
    pub fn try_lock(path: &Path) -> io::Result<Option<FileLock>> {
        Ok(Lock::acquire(open(path)?, false)?.map(|l| FileLock(Held::Exclusive(l))))
    }

    /// [`FileLock::shared`], or `None` while another process holds it exclusively. One that
    /// only waits for that is not in the way.
    pub fn try_shared(path: &Path) -> io::Result<Option<FileLock>> {
        let f = open(path)?;
        loop {
            match f.try_lock_shared() {
                Ok(()) => return Ok(Some(FileLock(Held::Open(f)))),
                Err(TryLockError::WouldBlock) => return Ok(None),
                Err(TryLockError::Error(e)) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(TryLockError::Error(e)) => return Err(e),
            }
        }
    }

    /// Lock the open file `f`, which keeps that until it is closed. `false` while another has it.
    pub(crate) fn try_file(f: &File) -> io::Result<bool> {
        loop {
            match f.try_lock() {
                Ok(()) => return Ok(true),
                Err(TryLockError::WouldBlock) => return Ok(false),
                Err(TryLockError::Error(e)) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(TryLockError::Error(e)) => return Err(e),
            }
        }
    }

    /// [`FileLock::try_lock`] on a file that exists: `None` also when there is none. A
    /// file listed a moment ago and removed since is not made again.
    pub fn try_lock_existing(path: &Path) -> io::Result<Option<FileLock>> {
        let f = match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
        {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        Ok(Lock::acquire(f, false)?.map(|l| FileLock(Held::Exclusive(l))))
    }

    /// Replace the locked file's contents (what other processes read beside the lock).
    pub fn rewrite(&self, bytes: &[u8]) -> io::Result<()> {
        use std::io::{Seek, Write};
        let mut f = self.0.file();
        f.set_len(0)?;
        f.seek(io::SeekFrom::Start(0))?;
        f.write_all(bytes)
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
        let f = open(path)?;
        loop {
            match f.lock_shared() {
                Ok(()) => return Ok(FileLock(Held::Open(f))),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }

    /// [`FileLock::lock`] for async code. The wait has a thread of its own, which
    /// does not hold up the end of the program, as a blocking task of the runtime
    /// would. If nobody waits any longer, the thread lets the lock go.
    pub async fn wait(path: PathBuf) -> io::Result<FileLock> {
        Self::wait_for(move || FileLock::lock(&path)).await
    }

    /// [`FileLock::shared`] in the same way.
    pub async fn wait_shared(path: PathBuf) -> io::Result<FileLock> {
        Self::wait_for(move || FileLock::shared(&path)).await
    }

    async fn wait_for(
        take: impl FnOnce() -> io::Result<FileLock> + Send + 'static,
    ) -> io::Result<FileLock> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name("lock".into())
            .spawn(move || drop(tx.send(take())))?;
        rx.await.map_err(io::Error::other)?
    }

    /// Take the directory `path` itself, which has to exist, or `None` while another has it.
    pub fn try_dir(path: &Path) -> io::Result<Option<FileLock>> {
        Ok(Lock::acquire(File::open(path)?, false)?.map(|l| FileLock(Held::Exclusive(l))))
    }

    /// Lock the open file `f` by `lock`, as [`FileLock::try_file`] does, however often that
    /// fails. `pause` is between two tries.
    pub(crate) fn insist(
        f: File,
        lock: &dyn Fn(&File) -> io::Result<bool>,
        pause: &dyn Fn(),
    ) -> FileLock {
        let mut told = false;
        loop {
            match lock(&f) {
                Ok(true) => return FileLock(Held::Open(f)),
                Ok(false) => {}
                Err(e) if !told => {
                    told = true;
                    tracing::warn!(%e, "cannot take a lock yet, trying on");
                }
                Err(_) => {}
            }
            pause();
        }
    }

    /// Wait for it.
    pub fn lock(path: &Path) -> io::Result<FileLock> {
        Ok(FileLock(Held::Exclusive(
            Lock::acquire(open(path)?, true)?.expect("waited for"),
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    /// A wait that is given up does not keep the lock that it then gets.
    #[tokio::test]
    async fn waited_for_from_async_code() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a.lock");
        let a = FileLock::try_lock(&p).unwrap().unwrap();
        let mut given_up = Box::pin(FileLock::wait(p.clone()));
        assert!(futures::poll!(&mut given_up).is_pending());
        drop(given_up);
        let mut b = Box::pin(FileLock::wait(p.clone()));
        assert!(futures::poll!(&mut b).is_pending());
        drop(a);
        let _b = b.await.unwrap();
        assert!(FileLock::try_lock(&p).unwrap().is_none());
    }

    /// A copy of the descriptor (what a child forked by another thread holds until
    /// `exec`) does not keep the lock past the drop.
    #[test]
    fn released_despite_a_copy() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a.lock");
        let a = FileLock::try_lock(&p).unwrap().unwrap();
        let _copy = a.0.file().try_clone().unwrap();
        drop(a);
        assert!(FileLock::try_lock(&p).unwrap().is_some());
    }
}
