//! The local seat lock shared with interactive receivers.
use std::fs::{File, OpenOptions};
use std::io::{Seek as _, Write as _};
use std::path::{Path, PathBuf};
pub struct FileLock {
    file: File,
}
impl Drop for FileLock {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        // SAFETY: explicitly unlock our description even if a fork still holds it.
        unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
    }
}
impl FileLock {
    /// Take the lock without waiting; `Ok(None)` when another holder has it. The holder's
    /// pid is written into the file for diagnostics.
    pub fn try_exclusive(path: &Path) -> std::io::Result<Option<FileLock>> {
        let file = open(path)?;
        if !flock(&file, libc::LOCK_EX | libc::LOCK_NB)? {
            return Ok(None);
        }
        Self::taken(file).map(Some)
    }

    /// Wait for the lock. The wait has a thread of its own, which does not hold up the
    /// end of the program, as a blocking task of the runtime would. If nobody waits any
    /// longer, the thread lets the lock go.
    pub async fn wait(path: PathBuf) -> std::io::Result<FileLock> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let take = move || {
            let file = open(&path)?;
            while !flock(&file, libc::LOCK_EX)? {}
            Self::taken(file)
        };
        std::thread::Builder::new()
            .name("lock".into())
            .spawn(move || drop(tx.send(take())))?;
        rx.await.map_err(std::io::Error::other)?
    }

    fn taken(file: File) -> std::io::Result<FileLock> {
        let mut lock = FileLock { file };
        lock.file.set_len(0)?;
        lock.file.rewind()?;
        let _ = writeln!(lock.file, "{}", std::process::id());
        Ok(lock)
    }
}
fn open(path: &Path) -> std::io::Result<File> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}
/// `false`: another holder has it, or a signal cut the wait short.
fn flock(f: &File, how: libc::c_int) -> std::io::Result<bool> {
    use std::os::fd::AsRawFd;
    // SAFETY: flock(2) on a descriptor this function borrows; no memory is shared.
    if unsafe { libc::flock(f.as_raw_fd(), how) } == 0 {
        return Ok(true);
    }
    let e = std::io::Error::last_os_error();
    match e.raw_os_error() {
        Some(libc::EWOULDBLOCK | libc::EINTR) => Ok(false),
        _ => Err(e),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read as _;
    /// The pid last written into a lock file, if any.
    pub fn holder(path: &Path) -> Option<u32> {
        let mut s = String::new();
        File::open(path).ok()?.read_to_string(&mut s).ok()?;
        s.trim().parse().ok()
    }
    #[tokio::test(start_paused = true)]
    async fn exclusive_until_dropped() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("x/seat.lock");
        let a = FileLock::try_exclusive(&p).unwrap().expect("free");
        assert!(
            FileLock::try_exclusive(&p).unwrap().is_none(),
            "a second open file description conflicts"
        );
        assert_eq!(holder(&p), Some(std::process::id()));
        drop(a);
        assert!(FileLock::try_exclusive(&p).unwrap().is_some());
    }
    /// A wait that is given up does not keep the lock that it then gets.
    #[tokio::test]
    async fn waited_for_until_the_holder_lets_go() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("bridge.lock");
        let a = FileLock::try_exclusive(&p).unwrap().expect("free");
        let mut given_up = Box::pin(FileLock::wait(p.clone()));
        assert!(futures::poll!(&mut given_up).is_pending());
        drop(given_up);
        let mut b = Box::pin(FileLock::wait(p.clone()));
        assert!(futures::poll!(&mut b).is_pending());
        drop(a);
        let _b = b.await.unwrap();
        assert!(FileLock::try_exclusive(&p).unwrap().is_none());
    }
    #[test]
    fn seat_lock_released_despite_a_forked_copy() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("seat.lock");
        let a = FileLock::try_exclusive(&p).unwrap().expect("free");
        // A fork shares this same open file description.
        let _copy = a.file.try_clone().unwrap();
        drop(a);
        assert!(FileLock::try_exclusive(&p).unwrap().is_some());
    }
}
