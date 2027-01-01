//! Exclusive `flock` locks on files: one builder taking a label's jobs on a host, one
//! git operation at a time on a shared clone, a run or a cache slot held by the process
//! using it (hgl-ai#1122). Released when dropped, by an explicit
//! `LOCK_UN`: a `flock` belongs to the open file description, and a child forked by
//! any thread holds a copy of it until `exec`, so closing the file alone does not
//! release it then.

use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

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

impl FileLock {
    /// Take it, or `None` when another process (or handle) holds it.
    pub fn try_lock(path: &Path) -> std::io::Result<Option<FileLock>> {
        Self::try_as(path, libc::LOCK_EX)
    }

    /// [`FileLock::shared`], or `None` while another process holds it exclusively. One that
    /// only waits for that is not in the way.
    pub fn try_shared(path: &Path) -> std::io::Result<Option<FileLock>> {
        Self::try_as(path, libc::LOCK_SH)
    }

    fn try_as(path: &Path, kind: libc::c_int) -> std::io::Result<Option<FileLock>> {
        Self::try_on(open(path)?, kind)
    }

    fn try_on(f: std::fs::File, kind: libc::c_int) -> std::io::Result<Option<FileLock>> {
        Ok(Self::try_flock(&f, kind)?.then(|| FileLock(f)))
    }

    /// Lock the open file `f`, which keeps that until it is closed. `false` while another has it.
    pub(crate) fn try_file(f: &std::fs::File) -> std::io::Result<bool> {
        Self::try_flock(f, libc::LOCK_EX)
    }

    fn try_flock(f: &std::fs::File, kind: libc::c_int) -> std::io::Result<bool> {
        loop {
            // SAFETY: a valid descriptor.
            if unsafe { libc::flock(f.as_raw_fd(), kind | libc::LOCK_NB) } == 0 {
                return Ok(true);
            }
            let e = std::io::Error::last_os_error();
            match e.raw_os_error() {
                Some(libc::EWOULDBLOCK) => return Ok(false),
                Some(libc::EINTR) => {}
                _ => return Err(e),
            }
        }
    }

    /// [`FileLock::try_lock`] on a file that exists: `None` also when there is none. A
    /// file listed a moment ago and removed since is not made again.
    pub fn try_lock_existing(path: &Path) -> std::io::Result<Option<FileLock>> {
        let f = match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
        {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        Self::try_on(f, libc::LOCK_EX)
    }

    /// Replace the locked file's contents (what other processes read beside the lock).
    pub fn rewrite(&self, bytes: &[u8]) -> std::io::Result<()> {
        use std::io::{Seek, Write};
        let mut f = &self.0;
        f.set_len(0)?;
        f.seek(std::io::SeekFrom::Start(0))?;
        f.write_all(bytes)
    }

    /// Add to the locked file's contents.
    pub fn append(&self, bytes: &[u8]) -> std::io::Result<()> {
        use std::io::{Seek, Write};
        let mut f = &self.0;
        f.seek(std::io::SeekFrom::End(0))?;
        f.write_all(bytes)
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

    /// [`FileLock::lock`] for async code. The wait has a thread of its own, which
    /// does not hold up the end of the program, as a blocking task of the runtime
    /// would. If nobody waits any longer, the thread lets the lock go.
    pub async fn wait(path: PathBuf) -> std::io::Result<FileLock> {
        Self::wait_for(move || FileLock::lock(&path)).await
    }

    /// [`FileLock::shared`] in the same way.
    pub async fn wait_shared(path: PathBuf) -> std::io::Result<FileLock> {
        Self::wait_for(move || FileLock::shared(&path)).await
    }

    async fn wait_for(
        take: impl FnOnce() -> std::io::Result<FileLock> + Send + 'static,
    ) -> std::io::Result<FileLock> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name("lock".into())
            .spawn(move || drop(tx.send(take())))?;
        rx.await.map_err(std::io::Error::other)?
    }

    /// Take the directory `path` itself, which has to exist, or `None` while another has it.
    pub fn try_dir(path: &Path) -> std::io::Result<Option<FileLock>> {
        Self::try_on(std::fs::File::open(path)?, libc::LOCK_EX)
    }

    /// Lock the open file `f` by `lock`, as [`FileLock::try_file`] does, however often that
    /// fails. `pause` is between two tries.
    pub(crate) fn insist(
        f: std::fs::File,
        lock: &dyn Fn(&std::fs::File) -> std::io::Result<bool>,
        pause: &dyn Fn(),
    ) -> FileLock {
        let mut told = false;
        loop {
            match lock(&f) {
                Ok(true) => return FileLock(f),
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
    pub fn lock(path: &Path) -> std::io::Result<FileLock> {
        let f = open(path)?;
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
