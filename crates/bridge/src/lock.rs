//! Exclusive `flock(2)` locks on files.
//!
//! - Turn lock in `clones/.locks`, keyed by seat and task directory: held for a turn. Its open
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
use std::sync::Arc;
use std::time::Duration;

use crate::proc::{self, TreeId};

/// Left by bridges from before the move. Never use this file to identify processes.
pub const TURN_LOCK: &str = "turn.lock";

pub enum TurnLock {
    Taken(FileLock),
    Busy(String),
}

#[derive(Clone, Copy)]
pub enum Purpose {
    Start,
    Inspect,
    Reap(Duration),
}

#[derive(Debug)]
pub struct FileLock {
    file: Arc<File>,
    /// A separate open, never flocked. The bridge can keep this for a panic
    /// reap without extending the lifetime of the child's read lock descriptor.
    writer: Option<Arc<File>>,
    path: PathBuf,
    /// Held only by the bridge or maintenance command. The agent inherits
    /// the prompt lock alone. No successor can start during a stray reap.
    owner: Option<File>,
    /// Explicitly unlock unless a child inherits the lock for a turn.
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
            if let Some(owner) = &self.owner {
                // SAFETY: this maintenance guard owns the companion flock too.
                unsafe { libc::flock(owner.as_raw_fd(), libc::LOCK_UN) };
            }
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
            file: Arc::new(file),
            writer: None,
            path: path.to_path_buf(),
            owner: None,
            unlock: true,
        }))
    }

    fn registry_path(work_root: &Path, key: &str) -> std::io::Result<PathBuf> {
        use sha2::{Digest, Sha256};
        let name = hex::encode(Sha256::digest(key.as_bytes()));
        Ok(hgl_ai_config::work_locks::ensure(work_root)?.join(format!("registry-{name}.lock")))
    }

    /// Try once so an inline seat operation can defer on contention.
    pub fn try_registry(work_root: &Path, key: &str) -> std::io::Result<Option<FileLock>> {
        Self::try_exclusive(&Self::registry_path(work_root, key)?)
    }

    /// Serialize host-local registry operations across processes. Lock files are stable:
    /// they must not be removed while another process may have one open.
    pub async fn registry(work_root: &Path, key: &str) -> std::io::Result<FileLock> {
        let path = Self::registry_path(work_root, key)?;
        loop {
            if let Some(held) = Self::try_exclusive(&path)? {
                return Ok(held);
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    /// A name outlives its checkout. Use only the two layout components, even
    /// for a tree that does not exist yet. Never unlink a lock file.
    fn turn_key(root: &Path, dir: &Path) -> std::io::Result<String> {
        use sha2::{Digest, Sha256};
        use std::path::Component::Normal;
        let invalid = || std::io::Error::other("expected a seat and task under work_root");
        let mut key = dir.strip_prefix(root).map_err(|_| invalid())?.components();
        let (Some(Normal(seat)), Some(Normal(task)), None) = (key.next(), key.next(), key.next())
        else {
            return Err(invalid());
        };
        // The layout accepts only ASCII. A Unicode alias such as the Kelvin
        // sign can otherwise resolve to the same checkout as an ASCII k.
        if !seat.as_encoded_bytes().is_ascii() || !task.as_encoded_bytes().is_ascii() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "turn lock names must be ASCII",
            ));
        }
        check_turn_dirs(dir)?;
        // Seat names are lowercase. Repository names allow mixed ASCII case
        // and even individual directories can have case folding enabled.
        let task = task.to_ascii_lowercase();
        let hash = hex::encode(
            Sha256::new()
                .chain_update(seat.to_ascii_lowercase().as_encoded_bytes())
                .chain_update(b"/")
                .chain_update(task.as_encoded_bytes())
                .finalize(),
        );
        Ok(hash)
    }

    fn open_turn(root: &Path, dir: &Path, purpose: Purpose) -> std::io::Result<Option<Self>> {
        use std::os::unix::fs::OpenOptionsExt as _;
        let hash = Self::turn_key(root, dir)?;
        let locks = hgl_ai_config::work_locks::ensure(root)?;
        let path = locks.join(format!("turn-{hash}.lock"));
        let flags = libc::O_NOFOLLOW | libc::O_NONBLOCK;
        let mut options = OpenOptions::new();
        options
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(flags);
        let not_regular = || std::io::Error::other("the turn lock is not a regular file");
        // Serialize ownership changes with the entire listing and reap, including
        // the gap between the last stray exiting and taking its prompt lock.
        let owner = options.open(path.with_extension("owner"))?;
        if !owner.metadata()?.is_file() {
            return Err(not_regular());
        }
        if !try_flock(&owner)? {
            return Ok(None);
        }
        // Darwin can keep even the brief open-before-flock window out of lsof.
        #[cfg(target_os = "macos")]
        let flags = if matches!(purpose, Purpose::Inspect) {
            flags | libc::O_EXLOCK
        } else {
            flags
        };
        let file = options.custom_flags(flags).open(&path).map_err(|e| {
            // Darwin rejects O_EXLOCK on a FIFO before fstat. Rust 1.98.1
            // classifies EOPNOTSUPP as Unsupported but misses Darwin's ENOTSUP.
            let unsupported = e.kind() == std::io::ErrorKind::Unsupported
                || (cfg!(target_os = "macos") && e.raw_os_error() == Some(libc::ENOTSUP));
            // Use the name only to explain a failed open, never to accept one.
            if unsupported && path.symlink_metadata().is_ok_and(|m| !m.is_file()) {
                not_regular()
            } else {
                e
            }
        })?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(not_regular());
        }
        let (file, writer) = if matches!(purpose, Purpose::Start) {
            use std::os::unix::fs::MetadataExt as _;
            let reader = options.write(false).create(false).open(&path)?;
            let other = reader.metadata()?;
            if (other.dev(), other.ino()) != (meta.dev(), meta.ino()) {
                return Err(std::io::Error::other("turn lock descriptors disagree"));
            }
            (reader, Some(Arc::new(file)))
        } else {
            (file, None)
        };
        Ok(Some(Self {
            file: Arc::new(file),
            writer,
            path,
            owner: Some(owner),
            unlock: false,
        }))
    }

    /// A waiting inspector must not appear in the ending turn's holder
    /// listing. Close a failed open before returning to the retry timer.
    fn inspect(root: &Path, dir: &Path) -> std::io::Result<Option<Self>> {
        let opened = Self::open_turn(root, dir, Purpose::Inspect);
        #[cfg(target_os = "macos")]
        if matches!(&opened, Err(e) if e.kind() == std::io::ErrorKind::WouldBlock) {
            return Ok(None);
        }
        let Some(lock) = opened? else { return Ok(None) };
        #[cfg(not(target_os = "macos"))]
        if !try_flock(&lock.file)? {
            return Ok(None);
        }
        Ok(Some(lock))
    }

    /// A non-blocking maintenance pass. Never change the previous input.
    pub fn try_turn(root: &Path, dir: &Path) -> std::io::Result<Option<Self>> {
        let Some(lock) = Self::inspect(root, dir)? else {
            return Ok(None);
        };
        Ok(match lock.acquired(dir, Purpose::Inspect)? {
            TurnLock::Taken(guard) => Some(guard),
            TurnLock::Busy(_) => None,
        })
    }

    /// While guarding an entire client, case variants share a guard but
    /// each checkout can have its own pre-transition lock.
    pub fn guard_turn(
        root: &Path,
        dir: &Path,
        held: &mut std::collections::BTreeMap<String, Self>,
    ) -> std::io::Result<bool> {
        use std::collections::btree_map::Entry;
        match held.entry(Self::turn_key(root, dir)?) {
            Entry::Occupied(_) => Ok(!legacy_busy(dir)?),
            Entry::Vacant(entry) => {
                let Some(lock) = Self::try_turn(root, dir)? else {
                    return Ok(false);
                };
                entry.insert(lock);
                Ok(true)
            }
        }
    }

    /// Allow transient fork copies to close before reporting contention. A reap
    /// only succeeds once this very descriptor holds the lock, even if the
    /// process listing failed or returned nothing.
    pub async fn turn(root: &Path, dir: &Path, purpose: Purpose) -> std::io::Result<TurnLock> {
        if matches!(purpose, Purpose::Inspect) {
            return match patient_turn(|| Self::inspect(root, dir)).await? {
                Some(lock) => lock.acquired(dir, purpose),
                None => Ok(TurnLock::Busy("held by another process".into())),
            };
        }
        let Some(lock) = patient_turn(|| Self::open_turn(root, dir, purpose)).await? else {
            return Ok(TurnLock::Busy(
                "held, holder not found (active bridge or maintenance guard)".into(),
            ));
        };
        let mut owner = lock.owner.as_ref().expect("turn guard");
        let spelling = dir
            .strip_prefix(root)
            .expect("validated layout")
            .as_os_str()
            .as_encoded_bytes();
        let acquire = || try_flock(&lock.file).map(|taken| taken.then_some(()));
        let acquired = patient_turn(acquire).await?.is_some();
        // A missing directory may have appeared while waiting for a stray.
        check_turn_dirs(dir)?;
        if !acquired {
            // Dispatch and salvage checked the generation of this exact
            // tree. Their evidence does not cover a case-folded sibling.
            if matches!(purpose, Purpose::Reap(_)) {
                let mut recorded = Vec::new();
                owner
                    .take(spelling.len() as u64 + 1)
                    .read_to_end(&mut recorded)?;
                if recorded != spelling {
                    return Ok(TurnLock::Busy(
                        "held, turn belongs to another or unknown tree".into(),
                    ));
                }
            }
            let tree = TreeId {
                lock: Some(lock.file.clone()),
                lock_path: Some(lock.path.clone()),
                ..TreeId::default()
            };
            let holders = proc::members(&tree);
            if holders.is_empty() {
                return Ok(TurnLock::Busy("held, holder not found".into()));
            }
            let Purpose::Reap(grace) = purpose else {
                return Ok(TurnLock::Busy(format!("pids {holders:?}")));
            };
            tracing::warn!(lock = %lock.path.display(), ?holders, "killing the holders of a turn lock");
            proc::reap(&tree, grace, Duration::from_secs(10)).await;
            if patient_turn(acquire).await?.is_none() {
                return Ok(TurnLock::Busy("a process survived the reap".into()));
            }
            check_turn_dirs(dir)?;
        }
        if matches!(purpose, Purpose::Start) {
            owner.set_len(0)?;
            owner.write_all(spelling)?;
        }
        lock.acquired(dir, purpose)
    }

    fn acquired(mut self, dir: &Path, purpose: Purpose) -> std::io::Result<TurnLock> {
        self.unlock = !matches!(purpose, Purpose::Start);
        if legacy_busy(dir)? {
            return Ok(TurnLock::Busy(
                "a turn started before the lock moved".into(),
            ));
        }
        if matches!(purpose, Purpose::Start) {
            self.clear()?;
        }
        Ok(TurnLock::Taken(self))
    }

    /// Clear at turn start or before committing removal. A failed clear must
    /// leave a tree to retry, and a crash after removal must leave no prompt.
    pub fn clear(&self) -> std::io::Result<()> {
        self.writer.as_ref().unwrap_or(&self.file).set_len(0)
    }

    /// A second descriptor of the same open file (and so of the lock), for a child.
    pub fn share(&self) -> std::io::Result<File> {
        self.file.try_clone()
    }

    /// Make `input` the content of the lock file, and return a descriptor of the lock that
    /// reads it from the start: a child's stdin that keeps the lock held.
    pub fn input(&self, input: &[u8]) -> std::io::Result<File> {
        let mut writer = self
            .writer
            .as_deref()
            .ok_or_else(|| std::io::Error::other("no turn input writer"))?;
        writer.set_len(0)?;
        writer.rewind()?;
        writer.write_all(input)?;
        let mut f = self.share()?;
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

/// The lock names a lexical seat/task pair. Resolving a link below the
/// configured root could give one working directory two independent locks.
/// Check the seat first, even when the task is missing or a dangling link.
fn check_turn_dirs(dir: &Path) -> std::io::Result<()> {
    let dir = dir.components().as_path();
    let seat = dir.parent().expect("validated seat and task");
    for path in [seat, dir] {
        match path.symlink_metadata() {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("{} must be a real directory", path.display()),
                ));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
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

/// One-release transition. Only a regular, locked old file can prove that
/// an earlier bridge still has a live turn. Never follow a link or wait on a FIFO.
fn legacy_busy(dir: &Path) -> std::io::Result<bool> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let path = dir.join(TURN_LOCK);
    match path.symlink_metadata() {
        Ok(m) if !m.is_file() => return Ok(false),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
        _ => {}
    }
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(f) => f,
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                || e.raw_os_error() == Some(libc::ELOOP) =>
        {
            return Ok(false);
        }
        Err(e) => return Err(e),
    };
    Ok(file.metadata()?.is_file() && !try_flock(&file)?)
}

#[cfg(unix)]
impl crate::seats::proc::TurnLock for FileLock {
    fn input(&self, input: &[u8]) -> std::io::Result<File> {
        FileLock::input(self, input)
    }

    fn listing_file(&self) -> Option<Arc<File>> {
        self.writer.clone()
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

#[cfg(test)]
mod tests {
    use super::*;

    async fn start(root: &Path, dir: &Path) -> FileLock {
        match FileLock::turn(root, dir, Purpose::Start).await.unwrap() {
            TurnLock::Taken(lock) => lock,
            TurnLock::Busy(why) => panic!("unexpected contention: {why}"),
        }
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
        use std::os::unix::fs::PermissionsExt as _;
        let dir = d.path().join("w1/demo-7");
        let t = FileLock::try_turn(d.path(), &dir)
            .unwrap()
            .unwrap()
            .path()
            .to_owned();
        assert!(hgl_ai_config::work_locks::is_turn_lock(
            t.file_name().unwrap().to_str().unwrap()
        ));
        assert_eq!(t.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        assert!(!dir.exists());
        std::fs::write(&t, "stale").unwrap();
        let a = start(d.path(), &dir).await;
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
        assert!(stdin.write_all(b"child write").is_err());
        let shared = a.share().unwrap();
        drop(a);
        assert!(
            FileLock::try_turn(d.path(), &dir).unwrap().is_none(),
            "the shared descriptors still hold it"
        );
        drop((shared, stdin));
        let _held = start(d.path(), &dir).await;
        assert_eq!(std::fs::metadata(&t).unwrap().len(), 0, "emptied again");
    }

    #[tokio::test(start_paused = true)]
    async fn a_kelvin_sign_alias_cannot_take_a_second_lock() {
        let root = tempfile::tempdir().unwrap();
        let _held = start(root.path(), &root.path().join("w1/k-7")).await;
        let alias = root.path().join("w1/\u{212a}-7");
        let error = FileLock::try_turn(root.path(), &alias).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[tokio::test(start_paused = true)]
    async fn linked_seats_and_tasks_cannot_start_a_second_turn_in_one_directory() {
        use std::os::unix::fs::symlink;
        let work = tempfile::tempdir().unwrap();
        let root = work.path();
        let inbox = root.join("w1/_inbox");
        std::fs::create_dir_all(&inbox).unwrap();
        let held = start(root, &inbox).await;
        held.input(b"first prompt").unwrap();
        std::fs::create_dir(root.join("w2")).unwrap();
        symlink(&inbox, root.join("w2/_inbox")).unwrap();
        symlink(root.join("w1"), root.join("w3")).unwrap();
        symlink(&inbox, root.join("w2/demo-7")).unwrap();
        for alias in ["w2/_inbox", "w3/_inbox", "w2/demo-7"] {
            let dir = root.join(alias);
            assert_eq!(dir.canonicalize().unwrap(), inbox.canonicalize().unwrap());
            for purpose in [
                Purpose::Start,
                Purpose::Inspect,
                Purpose::Reap(Duration::ZERO),
            ] {
                assert!(
                    matches!(
                        FileLock::turn(root, &dir, purpose).await,
                        Err(e) if e.kind() == std::io::ErrorKind::InvalidInput
                    ),
                    "accepted {alias}"
                );
            }
        }
        assert_eq!(std::fs::read(held.path()).unwrap(), b"first prompt");
    }

    #[tokio::test(start_paused = true)]
    async fn repository_case_variants_always_share_a_lock() {
        let root = tempfile::tempdir().unwrap();
        let mixed = root.path().join("w1/Demo-7-review");
        let lower = root.path().join("w1/demo-7-review");
        let held = start(root.path(), &mixed).await;
        let blocked = || FileLock::try_turn(root.path(), &lower).unwrap().is_none();
        assert!(blocked());
        std::fs::create_dir_all(&mixed).unwrap();
        assert!(blocked());
        std::fs::remove_dir(&mixed).unwrap();
        assert!(blocked());
        std::fs::create_dir(&lower).unwrap();
        assert!(blocked());
        drop(held);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stray_needs_an_exact_owner_before_listing() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let dir = root.join("w1/demo-7");
        let lock = start(root, &dir).await;
        let owner = lock.path().with_extension("owner");
        let _stray = lock.share().unwrap();
        // A parallel fork may retain the companion through every virtual retry.
        lock.owner.as_ref().unwrap().unlock().unwrap();
        drop(lock);
        let reap = Purpose::Reap(Duration::ZERO);
        assert!(matches!(
            FileLock::turn(root, &root.join("w1/Demo-7"), reap).await.unwrap(),
            TurnLock::Busy(why) if why.contains("unknown tree")
        ));
        std::fs::write(owner, []).unwrap();
        assert!(matches!(
            FileLock::turn(root, &dir, reap).await.unwrap(),
            TurnLock::Busy(why) if why.contains("unknown tree")
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_held_legacy_file_blocks_the_new_lock() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("w1/_inbox");
        std::fs::create_dir_all(&dir).unwrap();
        let legacy = dir.join(TURN_LOCK);
        let target = d.path().join("outside");
        std::fs::write(&target, "untouched").unwrap();
        std::fs::hard_link(&target, &legacy).unwrap();
        let old = File::open(&legacy).unwrap();
        old.try_lock().unwrap();
        for purpose in [
            Purpose::Start,
            Purpose::Inspect,
            Purpose::Reap(Duration::ZERO),
        ] {
            assert!(
                matches!(FileLock::turn(d.path(), &dir, purpose).await.unwrap(),
                TurnLock::Busy(why) if why.contains("before the lock moved"))
            );
        }
        assert!(FileLock::try_turn(d.path(), &dir).unwrap().is_none());
        // A parallel fork can retain this fixture descriptor until exec.
        old.unlock().unwrap();
        let lock = start(d.path(), &dir).await;
        lock.input(b"next prompt").unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "untouched");
        assert!(
            FileLock::try_turn(d.path(), &d.path().join("w2/_inbox"))
                .unwrap()
                .is_some()
        );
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
        let dir = d.path().join("w1/demo-1");
        let p = FileLock::try_turn(d.path(), &dir)
            .unwrap()
            .unwrap()
            .path()
            .to_owned();
        std::fs::remove_file(&p).unwrap();
        let c = std::ffi::CString::new(p.to_str().unwrap()).unwrap();
        // SAFETY: mkfifo(3) on a NUL-terminated path in our own temporary directory.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(FileLock::try_turn(d.path(), &dir).map(|l| l.is_some()));
        });
        let r = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("returned without waiting for a writer");
        let error = r.unwrap_err();
        if cfg!(target_os = "macos") {
            assert_eq!(error.to_string(), "the turn lock is not a regular file");
        }
    }

    /// The turn lock is not unlocked on drop: a forked child (the turn's agent) keeps it
    /// after the parent drops its lock, until it exits.
    #[cfg(unix)]
    #[tokio::test]
    async fn turn_lock_held_by_a_forked_child_after_drop() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("w1/demo-1");
        let a = start(d.path(), &p).await;
        let child = Forked::spawn();
        drop(a);
        let during = FileLock::try_turn(d.path(), &p).unwrap().is_none();
        child.finish();
        assert!(during, "the child still holds the turn lock");
        let _held = start(d.path(), &p).await;
    }
}
