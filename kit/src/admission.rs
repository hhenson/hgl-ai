//! Queue markers shared by tester and builder during handover.
//! Call under the pool lock. Each unit checks liveness and counts reservations.
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

pub const LEDGER_PREFIX: &str = ".pool.";

/// A fresh name per pool, even after a process restarts with the same PID.
pub fn ledger_path(dir: &Path) -> PathBuf {
    let nonce = uuid::Uuid::new_v4().simple();
    dir.join(format!("{LEDGER_PREFIX}{}.{nonce}", std::process::id()))
}

#[cfg(unix)]
fn identity(file: &File) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata()?;
    Ok((meta.dev(), meta.ino()))
}

#[cfg(windows)]
fn identity(file: &File) -> io::Result<(u64, u64)> {
    let (volume, index) = crate::windows::identity(file)?;
    Ok((volume.into(), index))
}

/// A process start token stays fixed across ledger rewrites but changes on PID reuse.
pub type StartToken = Box<dyn Fn(u32) -> io::Result<u64> + Send + Sync>;

/// Whether the process that has this PID now has this open ledger among its own
/// descriptors. A child of the owner can keep the lock after the PID has gone to another
/// process. Read only: compare the file's identity and send no signal.
pub type Holder = Box<dyn Fn(u32, &File) -> io::Result<bool> + Send + Sync>;

struct Peer {
    identity: (u64, u64),
    // Prevent inode recycling on Unix. On Windows a retained handle can
    // delay deletion and prevent the legacy writer reopening the name.
    #[cfg(unix)]
    _pin: File,
    legacy: Option<(u32, Lifetime)>,
}

pub struct Predecessors {
    peers: BTreeMap<PathBuf, Peer>,
    start: StartToken,
}

// Legacy suffixes are decimal counters. New writers use a fresh 32-digit hex nonce.
fn legacy_pid(path: &Path) -> Option<u32> {
    let (pid, suffix) = path
        .file_name()?
        .to_str()?
        .strip_prefix(LEDGER_PREFIX)?
        .split_once('.')?;
    if suffix.len() == 32 {
        return None;
    }
    suffix.parse::<u64>().ok()?;
    pid.parse().ok()
}

/// The first process of a PID namespace, as in a container. It is never replaced: when it
/// exits the kernel ends the namespace, and with it every child that could keep its lock.
const INIT: u32 = 1;

fn gone(e: &io::Error) -> bool {
    e.raw_os_error() == Some(libc::ESRCH) || e.kind() == io::ErrorKind::NotFound
}

/// What identifies the lifetime of a legacy PID.
#[derive(Debug, PartialEq, Eq)]
enum Lifetime {
    Started(u64),
    /// PID 1 without a readable token. No real token equals it, 0 included.
    Init,
}

fn lifetime(start: &StartToken, pid: u32) -> io::Result<Option<Lifetime>> {
    match start(pid) {
        // Callers refuse to open PID 1, so that nothing can signal it. The held lock shows
        // that it lives, and no other process follows it. A restarted container that
        // locks the same file again is not told apart and keeps the old place.
        Err(e) if gone(&e) && pid == INIT => Ok(Some(Lifetime::Init)),
        // The owner can exit without the gate.
        Err(e) if gone(&e) => Ok(None),
        result => result.map(|token| Some(Lifetime::Started(token))),
    }
}

impl Predecessors {
    /// Snapshot live peers before registering this pool under the same lock.
    /// It takes a held lock for its PID's own. [`Self::snapshot_held`] checks that.
    pub fn snapshot(
        dir: &Path,
        live: impl Fn(&Path) -> io::Result<bool>,
        start: StartToken,
    ) -> io::Result<Self> {
        Self::snapshot_held(dir, live, start, Box::new(|_, _| Ok(true)))
    }

    /// As [`Self::snapshot`], without the queue of a legacy PID that does not hold its
    /// ledger itself. Callers still count what such a ledger reserves.
    pub fn snapshot_held(
        dir: &Path,
        live: impl Fn(&Path) -> io::Result<bool>,
        start: StartToken,
        holds: Holder,
    ) -> io::Result<Self> {
        let mut peers = BTreeMap::new();
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if !entry
                .file_name()
                .to_string_lossy()
                .starts_with(LEDGER_PREFIX)
            {
                continue;
            }
            let path = entry.path();
            if !live(&path)? {
                continue;
            }
            // Before cleanup a legacy writer can relock the very same file
            // after a crash. Check the process lifetime as well as the file.
            let file = match File::open(&path) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                result => result?,
            };
            let legacy = if let Some(pid) = legacy_pid(&path) {
                let Some(id) = lifetime(&start, pid)? else {
                    continue;
                };
                // Ask after the token: a PID reused before it does not hold the file,
                // and one reused later has another token. PID 1 is not reused.
                let held = pid == INIT
                    || match holds(pid, &file) {
                        Err(e) if gone(&e) => false,
                        result => result?,
                    };
                if !held {
                    continue;
                }
                // The owner can die during the sample, leaving a reused PID's
                // token. Its replacement cannot relock until we release the gate.
                if !live(&path)? {
                    continue;
                }
                Some((pid, id))
            } else {
                None
            };
            peers.insert(
                path,
                Peer {
                    identity: identity(&file)?,
                    #[cfg(unix)]
                    _pin: file,
                    legacy,
                },
            );
        }
        Ok(Self { peers, start })
    }

    /// Only an earlier live queue holds up ordinary work. Legacy pools publish .wait.
    pub fn queued(&self, path: &Path) -> io::Result<bool> {
        let Some(peer) = self.peers.get(path) else {
            return Ok(false);
        };
        if !waiter(path).try_exists()? && !sidecar(path, "wait").try_exists()? {
            return Ok(false);
        }
        let current = match File::open(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            result => result?,
        };
        Ok(peer.identity == identity(&current)?
            && match &peer.legacy {
                Some((pid, id)) => lifetime(&self.start, *pid)?.as_ref() == Some(id),
                None => true,
            })
    }
}

pub fn sidecar(path: &Path, prefix: &str) -> PathBuf {
    path.with_file_name(format!(
        ".{prefix}{}",
        path.file_name().unwrap().to_string_lossy()
    ))
}

// A legacy reader must never wait for a successor's queue.
pub fn waiter(path: &Path) -> PathBuf {
    sidecar(path, "queued")
}

pub fn publish(path: &Path, queued: bool) -> io::Result<()> {
    if queued {
        File::create(waiter(path))?;
        return Ok(());
    }
    match fs::remove_file(waiter(path)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::testing::admission::{legacy, legacy_reuse};
    use crate::testing::hub_process::OwnedDir;
    use std::cell::Cell;
    use std::rc::Rc;

    const TOTAL: u64 = 100;

    struct Lock(File);

    impl Drop for Lock {
        fn drop(&mut self) {
            // Closing alone keeps the lock while another test's fork has a copy.
            let _ = self.0.unlock();
        }
    }

    fn lock(path: &Path) -> io::Result<Option<Lock>> {
        let file = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Lock(file))),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(e)) => Err(e),
        }
    }

    /// The least pool that follows this module's rules: one place in its own queue, and
    /// each held ledger counted.
    struct Pool {
        dir: PathBuf,
        path: PathBuf,
        _own: Lock,
        predecessors: Predecessors,
        reserved: Cell<u64>,
        waiting: Cell<Option<u64>>,
    }

    struct Client {
        pool: Rc<Pool>,
        gate: bool,
    }

    struct Permit {
        pool: Rc<Pool>,
        bytes: u64,
    }

    impl Drop for Permit {
        fn drop(&mut self) {
            let reserved = &self.pool.reserved;
            reserved.set(reserved.get() - self.bytes);
        }
    }

    fn open(dir: &Path, start: StartToken, holds: Option<Holder>) -> Rc<Pool> {
        let live = |path: &Path| lock(path).map(|free| free.is_none());
        let predecessors = match holds {
            Some(holds) => Predecessors::snapshot_held(dir, live, start, holds),
            None => Predecessors::snapshot(dir, live, start),
        };
        let path = ledger_path(dir);
        Rc::new(Pool {
            dir: dir.to_owned(),
            _own: lock(&path).unwrap().unwrap(),
            path,
            predecessors: predecessors.unwrap(),
            reserved: Cell::new(0),
            waiting: Cell::new(None),
        })
    }

    fn take(client: &Client, bytes: u64, queue: bool) -> Option<Permit> {
        let pool = &client.pool;
        let mut charge = pool.reserved.get();
        let mut queued = pool.waiting.get().is_some_and(|first| first != bytes);
        for entry in fs::read_dir(&pool.dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let name = entry.file_name();
            if path == pool.path || !name.to_string_lossy().starts_with(LEDGER_PREFIX) {
                continue;
            }
            if let Some(_stale) = lock(&path).unwrap() {
                fs::remove_file(&path).unwrap();
                let _ = fs::remove_file(waiter(&path));
                let _ = fs::remove_file(sidecar(&path, "wait"));
                continue;
            }
            let held = fs::read_to_string(&path).unwrap();
            charge += held.trim_end().parse::<u64>().unwrap();
            queued |= pool.predecessors.queued(&path).unwrap();
        }
        if (queued && !client.gate) || charge + bytes > TOTAL {
            if queue {
                pool.waiting.set(Some(bytes));
                publish(&pool.path, true).unwrap();
            }
            return None;
        }
        if pool.waiting.get() == Some(bytes) {
            pool.waiting.set(None);
            publish(&pool.path, false).unwrap();
        }
        pool.reserved.set(pool.reserved.get() + bytes);
        Some(Permit {
            pool: pool.clone(),
            bytes,
        })
    }

    #[test]
    fn legacy_handover() {
        let dir = OwnedDir::new("kit-admission").unwrap();
        legacy(
            dir.path(),
            lock,
            |start| {
                let pool = open(dir.path(), start, None);
                let client = |gate| Client {
                    pool: pool.clone(),
                    gate,
                };
                let (next, gate) = (client(false), client(true));
                (next, gate, pool.path.clone(), |_: u64| {})
            },
            take,
        );
    }

    #[test]
    fn a_reused_pid_does_not_inherit_a_place_from_a_childs_lock() {
        let dir = OwnedDir::new("kit-admission").unwrap();
        legacy_reuse(
            dir.path(),
            lock,
            |start, holds| {
                let pool = open(dir.path(), start, Some(holds));
                (Client { pool, gate: false }, |_: u64| {})
            },
            take,
        );
    }

    /// The place of a legacy ledger whose lock stays held, with its queue published.
    fn queued_after(pid: u32, start: StartToken, holds: Holder) -> io::Result<bool> {
        let dir = OwnedDir::new("kit-admission")?;
        let path = dir.path().join(format!("{LEDGER_PREFIX}{pid}.0"));
        fs::write(&path, b"60\n")?;
        fs::write(sidecar(&path, "wait"), b"[[0,0]]")?;
        Predecessors::snapshot_held(dir.path(), |_| Ok(true), start, holds)?.queued(&path)
    }

    fn os_error<T>(code: i32) -> io::Result<T> {
        Err(io::Error::from_raw_os_error(code))
    }

    #[test]
    fn a_pid_reused_between_the_token_and_the_holder_gets_no_place() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        // The owner answers the first read, whichever it is. Its successor answers the rest.
        let first = Arc::new(AtomicBool::new(true));
        let again = first.clone();
        let queued = queued_after(
            42,
            Box::new(move |_| {
                Ok(if first.swap(false, Ordering::SeqCst) {
                    1
                } else {
                    2
                })
            }),
            Box::new(move |_, _| Ok(again.swap(false, Ordering::SeqCst))),
        );
        assert!(!queued.unwrap());
    }

    #[test]
    fn only_a_gone_holder_loses_its_place_and_other_errors_fail_the_snapshot() {
        let ask = |code| {
            queued_after(
                42,
                Box::new(|_| Ok(1)),
                Box::new(move |_, _| os_error(code)),
            )
        };
        for code in [libc::ESRCH, libc::ENOENT] {
            assert!(!ask(code).unwrap());
        }
        assert_eq!(
            ask(libc::EACCES).unwrap_err().raw_os_error(),
            Some(libc::EACCES)
        );
    }

    #[test]
    fn pid_1_keeps_its_place_without_a_holder_read_or_a_token() {
        let gone: StartToken = Box::new(|_| os_error(libc::ESRCH));
        let zero: StartToken = Box::new(|_| Ok(0));
        assert_ne!(
            lifetime(&gone, INIT).unwrap(),
            lifetime(&zero, INIT).unwrap()
        );
        for start in [gone, zero] {
            let holds: Holder = Box::new(|_, _| panic!("asked for the holder of PID 1"));
            assert!(queued_after(INIT, start, holds).unwrap());
        }
    }
}
