//! Exclusive `flock(2)` locks on files.
//!
//! - Turn lock `<task_dir>/turn.lock` ([`FileLock::turn`]): held for a turn. Its open
//!   file is inherited by the agent, holding the turn's input ([`FileLock::input`]), so the
//!   lock stays held while any process of the turn keeps it, even if the bridge itself
//!   died; a second turn in that directory cannot start.
//! - Seat lock `<data_dir>/seats/<seat>.lock` ([`FileLock::try_exclusive`]): held by
//!   whoever serves the seat on this host, the bridge or an interactive session
//!   (PROTO-6), never both. It records the holder's pid. Dropping it unlocks the open
//!   file description explicitly (`LOCK_UN`): a child forked by another thread holds a
//!   copy of the descriptor until it execs, and closing ours alone would leave the seat
//!   held by that copy. A turn lock is not unlocked on drop: the turn's processes keep
//!   it on purpose.

use std::fs::{File, OpenOptions};
use std::io::{Read as _, Seek as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::proc::{self, TreeId};

pub const TURN_LOCK: &str = "turn.lock";

#[derive(Debug)]
pub struct FileLock {
    file: File,
    path: PathBuf,
    /// `LOCK_UN` on drop: a seat lock, not a turn lock.
    unlock: bool,
}

impl Drop for FileLock {
    fn drop(&mut self) {
        #[cfg(unix)]
        if self.unlock {
            use std::os::fd::AsRawFd;
            // SAFETY: flock(2) on our own open descriptor. Unlocks the open file
            // description, whoever else holds a copy of it.
            unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
        }
    }
}

impl FileLock {
    /// Take the lock without waiting; `Ok(None)` when another holder has it. The holder's
    /// pid is written into the file for diagnostics.
    pub fn try_exclusive(path: &Path) -> std::io::Result<Option<FileLock>> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        if !try_flock(&file)? {
            return Ok(None);
        }
        file.set_len(0)?;
        file.rewind()?;
        let _ = writeln!(file, "{}", std::process::id());
        Ok(Some(FileLock {
            file,
            path: path.to_path_buf(),
            unlock: true,
        }))
    }

    /// Take an existing turn lock as it is, for a pass that judges the tree (hgl-ai#538):
    /// never created, never followed through a symlink, never written. `Ok(None)` when a turn
    /// holds it; an error when it is missing, not a regular file, or replaced at its path
    /// since it was opened. Opened nonblocking: a FIFO at its path cannot stall the pass.
    /// Unlocked on drop.
    pub fn existing_turn(path: &Path) -> std::io::Result<Option<FileLock>> {
        #[cfg(unix)]
        {
            let file = open_removal_turn(path, false)?;
            verify_turn_file(&file, path)?;
            if !try_flock(&file)? {
                return Ok(None);
            }
            let lock = FileLock {
                file,
                path: path.to_path_buf(),
                unlock: true,
            };
            verify_turn_file(&lock.file, path)?;
            Ok(Some(lock))
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            Err(std::io::Error::other("turn locks are taken on Unix only"))
        }
    }

    /// Lock a displaced tree before salvaging it. Create a missing lock without
    /// writing to an existing file, and reap only after checking the lock's identity.
    #[cfg(unix)]
    pub async fn salvage_turn(path: &Path, grace: Duration) -> std::io::Result<Option<FileLock>> {
        let file = open_removal_turn(path, true)?;
        verify_turn_file(&file, path)?;
        let acquire = || try_flock(&file).map(|locked| locked.then_some(()));
        if patient_turn(acquire).await?.is_none() {
            let id = verify_turn_file(&file, path)?;
            if !reap_turn(path, id, grace).await || patient_turn(acquire).await?.is_none() {
                return Ok(None);
            }
        }
        let lock = FileLock {
            file,
            path: path.to_path_buf(),
            unlock: true,
        };
        verify_turn_file(&lock.file, path)?;
        Ok(Some(lock))
    }

    fn registry_path(work_root: &Path, key: &str) -> PathBuf {
        use sha2::{Digest, Sha256};
        let name = hex::encode(Sha256::digest(key.as_bytes()));
        work_root
            .join("clones/.locks")
            .join(format!("registry-{name}.lock"))
    }

    /// Try once so an inline seat operation can defer on contention.
    pub fn try_registry(work_root: &Path, key: &str) -> std::io::Result<Option<FileLock>> {
        Self::try_exclusive(&Self::registry_path(work_root, key))
    }

    /// Serialize host-local registry operations across processes. Lock files are stable:
    /// they must not be removed while another process may have one open.
    pub async fn registry(work_root: &Path, key: &str) -> std::io::Result<FileLock> {
        let path = Self::registry_path(work_root, key);
        loop {
            if let Some(held) = Self::try_exclusive(&path)? {
                return Ok(held);
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    /// A turn lock: the file is created if missing and opened read-only; taking the lock
    /// empties it (the previous turn's input).
    pub fn turn(path: &Path) -> std::io::Result<Option<FileLock>> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let w = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        let file = File::open(path)?;
        if !try_flock(&file)? {
            return Ok(None);
        }
        if file.metadata()?.len() > 0 {
            w.set_len(0)?;
        }
        Ok(Some(FileLock {
            file,
            path: path.to_path_buf(),
            unlock: false,
        }))
    }

    /// [`FileLock::turn`], retried a few times over a quarter second: a fork elsewhere
    /// in this process holds a copy of a just-closed descriptor until its exec.
    pub async fn turn_patiently(path: &Path) -> std::io::Result<Option<FileLock>> {
        patient_turn(|| Self::turn(path)).await
    }

    /// A second descriptor of the same open file (and so of the lock), for a child.
    pub fn share(&self) -> std::io::Result<File> {
        self.file.try_clone()
    }

    /// Make `input` the content of the lock file, and return a descriptor of the lock that
    /// reads it from the start: a child's stdin that keeps the lock held.
    pub fn input(&self, input: &[u8]) -> std::io::Result<File> {
        let mut w = OpenOptions::new().write(true).open(&self.path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let m = w.metadata()?;
            if self.id() != Some((m.dev(), m.ino())) {
                return Err(std::io::Error::other(format!(
                    "{} is no longer the locked file",
                    self.path.display()
                )));
            }
        }
        w.set_len(0)?;
        w.write_all(input)?;
        let mut f = self.file.try_clone()?;
        f.rewind()?;
        Ok(f)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The descriptor, for a child to inherit.
    #[cfg(unix)]
    pub fn fd(&self) -> std::os::fd::RawFd {
        std::os::fd::AsRawFd::as_raw_fd(&self.file)
    }

    /// Device and inode of the lock file, to find the processes that hold it.
    #[cfg(unix)]
    pub fn id(&self) -> Option<(u64, u64)> {
        use std::os::unix::fs::MetadataExt;
        self.file.metadata().ok().map(|m| (m.dev(), m.ino()))
    }
}

async fn patient_turn<T>(
    mut acquire: impl FnMut() -> std::io::Result<Option<T>>,
) -> std::io::Result<Option<T>> {
    for _ in 0..5 {
        if let Some(lock) = acquire()? {
            return Ok(Some(lock));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    acquire()
}

#[cfg(unix)]
fn open_removal_turn(path: &Path, create: bool) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    OpenOptions::new()
        .read(true)
        .write(create)
        .create(create)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}

#[cfg(unix)]
fn verify_turn_file(file: &File, path: &Path) -> std::io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt as _;
    let held = file.metadata()?;
    if !held.is_file() {
        return Err(std::io::Error::other("the turn lock is not a regular file"));
    }
    let id = (held.dev(), held.ino());
    let now = std::fs::symlink_metadata(path)?;
    if !now.is_file() || (now.dev(), now.ino()) != id {
        return Err(std::io::Error::other("the turn lock was replaced"));
    }
    Ok(id)
}

#[cfg(unix)]
impl crate::seats::proc::TurnLock for FileLock {
    fn input(&self, input: &[u8]) -> std::io::Result<File> {
        FileLock::input(self, input)
    }

    fn id(&self) -> Option<(u64, u64)> {
        FileLock::id(self)
    }

    fn path(&self) -> &Path {
        FileLock::path(self)
    }
}

/// The pid last written into a lock file, if any.
pub fn holder(path: &Path) -> Option<u32> {
    let mut s = String::new();
    File::open(path).ok()?.read_to_string(&mut s).ok()?;
    s.trim().parse().ok()
}

#[cfg(unix)]
fn try_flock(f: &File) -> std::io::Result<bool> {
    use std::os::fd::AsRawFd;
    // SAFETY: flock(2) on a descriptor this function borrows; no memory is shared.
    let r = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if r == 0 {
        return Ok(true);
    }
    let e = std::io::Error::last_os_error();
    if e.raw_os_error() == Some(libc::EWOULDBLOCK) {
        Ok(false)
    } else {
        Err(e)
    }
}

#[cfg(not(unix))]
fn try_flock(_: &File) -> std::io::Result<bool> {
    Ok(true)
}

/// The live holders of the turn lock, or the PID written into the lock file.
pub fn holders(p: &Path) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let Ok(m) = std::fs::metadata(p) {
            let pids = proc::members(&TreeId {
                lock: Some((m.dev(), m.ino())),
                lock_path: Some(p.to_path_buf()),
                ..TreeId::default()
            });
            if !pids.is_empty() {
                return format!("pids {pids:?}");
            }
        }
    }
    match holder(p) {
        Some(pid) => format!("the lock file names pid {pid}"),
        None => "unknown".into(),
    }
}

/// Kill whatever still holds a turn lock (a stray of an earlier turn). `true` when none is left.
pub async fn reap_lock_holders(path: &Path, grace: Duration) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let Ok(m) = std::fs::metadata(path) else {
            return true;
        };
        reap_turn(path, (m.dev(), m.ino()), grace).await
    }
    #[cfg(not(unix))]
    {
        let _ = (path, grace);
        true
    }
}

#[cfg(unix)]
async fn reap_turn(path: &Path, id: (u64, u64), grace: Duration) -> bool {
    let t = TreeId {
        lock: Some(id),
        lock_path: Some(path.to_path_buf()),
        ..TreeId::default()
    };
    tracing::warn!(lock = %path.display(), holders = ?proc::members(&t), "killing the holders of a turn lock");
    proc::reap(&t, grace, Duration::from_secs(10)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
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
        let t = d.path().join("y/turn.lock");
        std::fs::create_dir_all(t.parent().unwrap()).unwrap();
        std::fs::write(&t, "stale").unwrap();
        let a = FileLock::turn(&t).unwrap().expect("free");
        assert_eq!(
            std::fs::metadata(&t).unwrap().len(),
            0,
            "taking a turn lock empties it"
        );
        assert!(a.id().is_some());
        let mut stdin = a.input(b"the prompt\n").unwrap();
        let mut got = String::new();
        stdin.read_to_string(&mut got).unwrap();
        assert_eq!(got, "the prompt\n", "the descriptor reads the input");
        let shared = a.share().unwrap();
        drop(a);
        assert!(
            FileLock::turn(&t).unwrap().is_none(),
            "the shared descriptors still hold it"
        );
        drop((shared, stdin));
        assert!(FileLock::turn_patiently(&t).await.unwrap().is_some());
        assert_eq!(std::fs::metadata(&t).unwrap().len(), 0, "emptied again");
    }

    /// A forked child holding copies of this process's descriptors until it is killed:
    /// what a child forked by another thread is until its exec.
    #[cfg(unix)]
    struct Forked(libc::pid_t);

    #[cfg(unix)]
    impl Forked {
        fn spawn() -> Forked {
            // SAFETY: the child calls only the async-signal-safe pause(2) until killed.
            let pid = unsafe { libc::fork() };
            assert!(pid >= 0, "fork");
            if pid == 0 {
                loop {
                    // SAFETY: no arguments; waits for the parent's SIGKILL.
                    unsafe { libc::pause() };
                }
            }
            Forked(pid)
        }

        fn finish(self) {
            let mut st = 0;
            // SAFETY: the child forked above, killed and reaped here.
            unsafe {
                assert_eq!(libc::kill(self.0, libc::SIGKILL), 0);
                assert_eq!(libc::waitpid(self.0, &mut st, 0), self.0);
            }
            assert!(libc::WIFSIGNALED(st));
        }
    }

    /// The seat lock is released when dropped, though a forked child still holds a copy
    /// of its descriptor (#68).
    #[cfg(unix)]
    #[test]
    fn seat_lock_released_despite_a_forked_copy() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("seat.lock");
        let a = FileLock::try_exclusive(&p).unwrap().expect("free");
        let child = Forked::spawn();
        drop(a);
        let again = FileLock::try_exclusive(&p).unwrap();
        child.finish();
        assert!(again.is_some(), "the forked copy does not keep the seat");
    }

    /// hgl-ai#538 (r6 on 213acbce): a FIFO at the turn lock's path is refused at once, not
    /// waited on for a writer.
    #[cfg(unix)]
    #[test]
    fn an_existing_turn_lock_that_is_a_fifo_is_refused_without_blocking() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join(TURN_LOCK);
        let c = std::ffi::CString::new(p.to_str().unwrap()).unwrap();
        // SAFETY: mkfifo(3) on a NUL-terminated path in our own temporary directory.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(FileLock::existing_turn(&p).map(|l| l.is_some()));
        });
        let r = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("returned without waiting for a writer");
        assert!(r.is_err(), "{r:?}");
    }

    /// The turn lock is not unlocked on drop: a forked child (the turn's agent) keeps it
    /// after the parent drops its lock, until it exits.
    #[cfg(unix)]
    #[tokio::test]
    async fn turn_lock_held_by_a_forked_child_after_drop() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join(TURN_LOCK);
        let a = FileLock::turn(&p).unwrap().expect("free");
        let child = Forked::spawn();
        drop(a);
        let during = FileLock::turn(&p).unwrap().is_none();
        child.finish();
        assert!(during, "the child still holds the turn lock");
        assert!(FileLock::turn_patiently(&p).await.unwrap().is_some());
    }
}
