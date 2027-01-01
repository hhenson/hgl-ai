//! The local seat lock shared with interactive receivers.
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{Seek as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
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

    /// Share the lock without waiting; `Ok(None)` when somebody has it alone. Whoever takes
    /// it alone finds it taken until the last that shares it is gone, in any process.
    pub fn try_shared(path: &Path) -> std::io::Result<Option<FileLock>> {
        let file = open(path)?;
        Ok(flock(&file, libc::LOCK_SH | libc::LOCK_NB)?.then(|| FileLock { file }))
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

    /// Whether nobody holds the lock at `path`. It makes no file, and leaves the one
    /// that is there as it is.
    pub fn is_free(path: &Path) -> std::io::Result<bool> {
        let file = match OpenOptions::new().read(true).write(true).open(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(true),
            file => file?,
        };
        // The probe's own lock goes as `held` does.
        let held = flock(&file, libc::LOCK_EX | libc::LOCK_NB)?.then(|| FileLock { file });
        Ok(held.is_some())
    }
}

/// The locks of a bridge's process in its data directory. They go after its runtime,
/// which ends what was cut short: the next bridge must not recover that before.
#[derive(Default)]
pub struct Locks {
    /// `bridge.lock`, of the bridge that serves.
    pub serving: Option<FileLock>,
    /// `bridge.finishing`, of the one that ends its last turns beside it.
    pub finishing: Option<FileLock>,
}

/// A seat's lock file as this process has it, for all that act for the seat here.
pub struct SeatLock {
    file: FileLock,
    served: AtomicBool,
    /// Of the lock of a tree's user: its turns here, each with the ID that roles gets once
    /// the command is about to start. The file has the IDs for the other bridge.
    turns: Mutex<BTreeMap<u64, Option<String>>>,
}

impl SeatLock {
    fn set_turns(
        &self,
        change: impl FnOnce(&mut BTreeMap<u64, Option<String>>),
    ) -> std::io::Result<()> {
        let mut turns = self.turns.lock().unwrap();
        change(&mut turns);
        let text = serde_json::to_vec(&turns.values().collect::<Vec<_>>())?;
        // Cut short, it is no list, and no turn is known by it.
        let mut file = &self.file.file;
        file.set_len(0)?;
        file.rewind()?;
        file.write_all(&text)
    }
}

/// The hold of the one that serves a control seat, retires it or forgets its sessions.
pub type Serving = Arc<ServingLock>;

pub struct ServingLock(Arc<SeatLock>);

impl Drop for ServingLock {
    fn drop(&mut self) {
        self.0.served.store(false, Ordering::Release);
    }
}

/// What a turn in a task's tree holds, shared with the other turns there in this process.
pub struct TurnLock {
    at: u64,
    user: Arc<SeatLock>,
    _turns: Arc<SeatLock>,
    _tree: Arc<SeatLock>,
}

impl TurnLock {
    /// The turn's command starts with this ID.
    pub fn starts(&self, id: &str) -> std::io::Result<()> {
        self.user.set_turns(|turns| {
            turns.insert(self.at, Some(id.into()));
        })
    }
}

impl Drop for TurnLock {
    fn drop(&mut self) {
        // A file that is not written names no live turn, and the claims wait.
        let _ = self.user.set_turns(|turns| {
            turns.remove(&self.at);
        });
    }
}

/// What frees an ended claim on a task's tree holds: no turn of its user is in the tree, nor
/// is admitted, in any bridge. It shares the tree's lock, so who needs that alone stays out
/// until it goes, also where the turns that were there end before it.
pub struct FreeLock {
    data: PathBuf,
    tree: String,
    user: String,
    task: Option<FileLock>,
    _user: FileLock,
    _tree: FileLock,
}

impl FreeLock {
    /// Whether the lock that roles keeps for the task can be taken: each turn in the tree has
    /// a lock of its own there, as `own` says of its user and ID. No turn is admitted from
    /// then on. A turn whose command has not got that far can still need the task's.
    pub fn task(&mut self, own: impl Fn(&str, &str) -> bool) -> std::io::Result<bool> {
        let Some(task) = alone(&self.data, &admits(&self.tree))? else {
            return Ok(false);
        };
        for entry in std::fs::read_dir(self.data.join("seats"))? {
            let entry = entry?;
            let name = entry.file_name();
            let user = name.to_str().and_then(|name| name.strip_suffix(USER));
            let Some(user) = user.filter(|user| {
                let end = user.strip_prefix(&self.tree);
                end.is_some_and(|end| end.starts_with('=')) && *user != self.user
            }) else {
                continue;
            };
            if FileLock::is_free(&entry.path())? {
                continue;
            }
            let text = std::fs::read(entry.path())?;
            let turns = serde_json::from_slice::<Vec<Option<String>>>(&text);
            let named = |turn: &Option<String>| turn.as_ref().is_some_and(|id| own(user, id));
            if !turns.is_ok_and(|turns| turns.iter().all(named)) {
                return Ok(false);
            }
        }
        self.task = Some(task);
        Ok(true)
    }
}

/// The seat locks of this process, `DATA/seats/NAME.lock`. Two bridges of one host have
/// one data directory, and only the one that has a seat's lock acts for the seat
/// (hgl-ai#4953). A topic goes by the lock of its control seat. A task's tree has a lock
/// too, by its key `HOST=REPO=ISSUE`, which is no seat's name: the turns there share it
/// with what frees a claim ([`TurnLock`], [`FreeLock`], hgl-ai#5032), and a follow command, a
/// cleanup or a bridge from before this has it alone ([`alone`]).
///
/// Each lock is one open file for as long as anything here has it. The README, "Open files of
/// a worker", says what does.
#[derive(Default)]
pub struct SeatLocks(Mutex<BTreeMap<String, Weak<SeatLock>>>);

impl SeatLocks {
    /// The lock `name`, shared with whoever has it in this process. None: another
    /// process has it.
    pub fn share(&self, data: &Path, name: &str) -> std::io::Result<Option<Arc<SeatLock>>> {
        self.open(data, name, FileLock::try_exclusive)
    }

    fn open(
        &self,
        data: &Path,
        name: &str,
        take: impl FnOnce(&Path) -> std::io::Result<Option<FileLock>>,
    ) -> std::io::Result<Option<Arc<SeatLock>>> {
        let mut held = self.0.lock().unwrap();
        if let Some(lock) = held.get(name).and_then(Weak::upgrade) {
            return Ok(Some(lock));
        }
        held.retain(|_, lock| lock.strong_count() > 0);
        let Some(file) = take(&file(data, name))? else {
            return Ok(None);
        };
        let lock = Arc::new(SeatLock {
            file,
            served: AtomicBool::new(false),
            turns: Default::default(),
        });
        held.insert(name.into(), Arc::downgrade(&lock));
        Ok(Some(lock))
    }

    /// The hold of a turn of `user` in the tree `tree`. None: another bridge has a turn there,
    /// somebody has the tree alone, or a claim is being freed that the turn could meet.
    pub fn turn(&self, data: &Path, tree: &str, user: &str) -> std::io::Result<Option<TurnLock>> {
        let Some(_tree) = self.open(data, tree, FileLock::try_shared)? else {
            return Ok(None);
        };
        // Until the turn is in its user's file.
        let Some(_admits) = FileLock::try_shared(&file(data, &admits(tree)))? else {
            return Ok(None);
        };
        let Some(_turns) = self.share(data, &format!("{tree}.turns"))? else {
            return Ok(None);
        };
        let Some(user) = self.share(data, &format!("{user}.user"))? else {
            return Ok(None);
        };
        let mut at = 0;
        user.set_turns(|turns| {
            at = turns.last_key_value().map_or(0, |(last, _)| last + 1);
            turns.insert(at, None);
        })?;
        Ok(Some(TurnLock {
            at,
            user,
            _turns,
            _tree,
        }))
    }

    /// The lock of a control seat, for one holder. None: another has it, here or not.
    pub fn serve(&self, data: &Path, name: &str) -> std::io::Result<Option<Serving>> {
        let lock = self.share(data, name)?;
        Ok(lock
            .filter(|lock| !lock.served.swap(true, Ordering::AcqRel))
            .map(|lock| Arc::new(ServingLock(lock))))
    }

    /// Whether another process has the lock `name`.
    pub fn elsewhere(&self, data: &Path, name: &str) -> std::io::Result<bool> {
        let held = self.0.lock().unwrap();
        if held.get(name).is_some_and(|lock| lock.strong_count() > 0) {
            return Ok(false);
        }
        Ok(!FileLock::is_free(&file(data, name))?)
    }
}

/// The lock `name` for this one holder. None: another has it, here or not.
pub fn alone(data: &Path, name: &str) -> std::io::Result<Option<FileLock>> {
    FileLock::try_exclusive(&file(data, name))
}

/// The hold of what frees an ended claim of `user` on the tree `tree`. None: somebody has the
/// tree alone, a turn of the user is there, or a claim of the user is being freed.
pub fn free(data: &Path, tree: &str, user: &str) -> std::io::Result<Option<FreeLock>> {
    let Some(_tree) = FileLock::try_shared(&file(data, tree))? else {
        return Ok(None);
    };
    let _user = alone(data, &format!("{user}.user"))?;
    Ok(_user.map(|_user| FreeLock {
        data: data.into(),
        tree: tree.into(),
        user: user.into(),
        task: None,
        _user,
        _tree,
    }))
}

/// How the file of a tree's user ends ([`SeatLocks::turn`]).
const USER: &str = ".user.lock";

/// Shared by each admission to the tree, and had alone by a free that lets none begin.
fn admits(tree: &str) -> String {
    format!("{tree}.admits")
}

fn file(data: &Path, name: &str) -> PathBuf {
    data.join("seats").join(format!("{name}.lock"))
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
    fn a_probe_makes_no_file_and_takes_no_lock() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("bridge.finishing");
        assert!(FileLock::is_free(&p).unwrap());
        assert!(!p.exists());
        let held = FileLock::try_exclusive(&p).unwrap().expect("free");
        assert!(!FileLock::is_free(&p).unwrap());
        assert_eq!(holder(&p), Some(std::process::id()));
        drop(held);
        assert!(FileLock::is_free(&p).unwrap());
        assert!(FileLock::try_exclusive(&p).unwrap().is_some());
    }
    #[test]
    fn a_process_shares_a_seats_lock_and_has_one_that_serves() {
        let d = tempfile::tempdir().unwrap();
        // Each registry stands for a process.
        let (one, two) = (SeatLocks::default(), SeatLocks::default());
        let serving = one.serve(d.path(), "desk").unwrap().expect("free");
        assert!(one.serve(d.path(), "desk").unwrap().is_none());
        let shared = one.share(d.path(), "desk").unwrap().expect("shared");
        assert!(!one.elsewhere(d.path(), "desk").unwrap());
        assert!(two.share(d.path(), "desk").unwrap().is_none());
        assert!(two.elsewhere(d.path(), "desk").unwrap());
        assert!(alone(d.path(), "desk").unwrap().is_none());
        // What shares it keeps it from the other process, and not from this one.
        drop(serving);
        assert!(two.serve(d.path(), "desk").unwrap().is_none());
        drop(one.serve(d.path(), "desk").unwrap().expect("not served"));
        drop(shared);
        assert!(two.serve(d.path(), "desk").unwrap().is_some());
        assert!(!one.elsewhere(d.path(), "desk").unwrap());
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
