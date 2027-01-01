//! The locks between the bridges of one host, in their data directory.
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::{Seek as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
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

/// A seat, or the tree of a task, as this process has it, for all that act for it here.
/// It goes with the last of them.
pub struct SeatLock {
    name: String,
    of: Arc<Mutex<Held>>,
    /// The byte that it took of the seats' file. A tree has none.
    byte: Option<libc::off_t>,
    /// Its own lock file: of a tree always, of a seat only once the bridge leaves.
    file: Mutex<Option<FileLock>>,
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
        let own = self.file.lock().unwrap();
        let own = own.as_ref().ok_or(std::io::ErrorKind::NotFound)?;
        // Cut short, it is no list, and no turn is known by it.
        let mut file = &own.file;
        file.set_len(0)?;
        file.rewind()?;
        file.write_all(&text)
    }
}

impl Drop for SeatLock {
    fn drop(&mut self) {
        // The name, its byte and its file go as one for who shares the name here.
        let mut held = self.of.lock().unwrap_or_else(PoisonError::into_inner);
        drop(self.file.get_mut().map(Option::take));
        held.locks.remove(&self.name);
        if let Some(byte) = self.byte
            && let Some(seats) = &mut held.seats
            && let Err(error) = seats.release(byte)
        {
            tracing::warn!("the lock of {} is not let go: {error}", self.name);
        }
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

/// The one file whose ranges are the locks of all seats, `DATA/bridge.seats`. A range is
/// of the open file and not of the process, so it conflicts with that of another bridge,
/// and it is free once the process is gone. Within the process it conflicts with nothing:
/// there [`Held::locks`] decides, and `taken` where two names have one byte.
struct Seats {
    file: File,
    /// The bytes that this process has, each for one name.
    taken: BTreeSet<libc::off_t>,
    data: PathBuf,
}

impl Seats {
    fn open(data: &Path) -> std::io::Result<Self> {
        Ok(Self {
            file: open(&data.join("bridge.seats"))?,
            taken: BTreeSet::new(),
            data: data.into(),
        })
    }

    /// Two versions of the bridge meet in this file, so where a seat has its byte never
    /// changes. Nothing is written there.
    fn byte(name: &str) -> libc::off_t {
        let hash = Sha256::digest(name);
        (u64::from_be_bytes(hash[..8].try_into().unwrap()) >> 2) as _
    }

    fn range(byte: libc::off_t, kind: libc::c_int) -> libc::flock {
        // SAFETY: `flock` is plain integers. Zero is also the `l_pid` that is asked for.
        let mut range: libc::flock = unsafe { std::mem::zeroed() };
        range.l_type = kind as _;
        range.l_whence = libc::SEEK_SET as _;
        range.l_start = byte;
        range.l_len = 1;
        range
    }

    fn ask(&self, how: libc::c_int, range: &mut libc::flock) -> std::io::Result<()> {
        use std::os::fd::AsRawFd;
        // SAFETY: fcntl(2) on a descriptor that `self` owns, and `range` outlives the call.
        if unsafe { libc::fcntl(self.file.as_raw_fd(), how, std::ptr::from_mut(range)) } == -1 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    /// `false`: another bridge has it, or another name here.
    fn take(&mut self, byte: libc::off_t) -> std::io::Result<bool> {
        if self.taken.contains(&byte) {
            return Ok(false);
        }
        let mut range = Self::range(byte, libc::F_WRLCK as _);
        match self.ask(libc::F_OFD_SETLK, &mut range) {
            Ok(()) => Ok(self.taken.insert(byte)),
            Err(e) if matches!(e.raw_os_error(), Some(libc::EAGAIN | libc::EACCES)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Let go of a byte that [`Seats::take`] gave.
    fn release(&mut self, byte: libc::off_t) -> std::io::Result<()> {
        self.taken.remove(&byte);
        let mut range = Self::range(byte, libc::F_UNLCK as _);
        self.ask(libc::F_OFD_SETLK, &mut range)
    }

    /// Whether [`Seats::take`] would give it.
    fn is_free(&self, byte: libc::off_t) -> std::io::Result<bool> {
        if self.taken.contains(&byte) {
            return Ok(false);
        }
        let mut range = Self::range(byte, libc::F_WRLCK as _);
        self.ask(libc::F_OFD_GETLK, &mut range)?;
        Ok(range.l_type == libc::F_UNLCK as libc::c_short)
    }
}

struct Entry {
    lock: Weak<SeatLock>,
    /// It is for one holder, and nobody here shares it.
    sole: bool,
}

#[derive(Default)]
struct Held {
    /// What this process has. A lock takes its name out as it goes, so one that is there
    /// and has no holder is about to.
    locks: BTreeMap<String, Entry>,
    seats: Option<Seats>,
    /// The bridge leaves: each seat has its own file too.
    leaving: bool,
}

impl Held {
    fn seats(&mut self, data: &Path) -> std::io::Result<&mut Seats> {
        if self.seats.is_none() {
            self.seats = Some(Seats::open(data)?);
        }
        Ok(self.seats.as_mut().unwrap())
    }
}

/// The locks of the seats and the trees that this process has. Two bridges of one host
/// have one data directory, and only the one that has a seat's lock acts for the seat
/// (hgl-ai#4953). A topic goes by the lock of its control seat.
///
/// A worker that waits has its lock all the time, so the seats share one open file
/// ([`Seats`], hgl-ai#8045). A bridge from before that knows only `DATA/seats/NAME.lock`:
/// that file is looked at before a seat is taken, and taken by a bridge that leaves
/// ([`SeatLocks::leave`]), since only then can an older one serve beside it.
///
/// A task's tree has a file of its own, by its key `HOST=REPO=ISSUE`, which is no seat's
/// name: the turns there share it with what frees a claim ([`TurnLock`], [`FreeLock`],
/// hgl-ai#5032), and a follow command, a cleanup or a bridge from before this has it alone
/// ([`alone`]). The README, "Open files of a worker", says how long each has it.
#[derive(Default)]
pub struct SeatLocks(Arc<Mutex<Held>>);

impl SeatLocks {
    /// The lock of the seat `name`, shared with whoever has it in this process. None:
    /// another process has it, or another seat here has its byte.
    pub fn share(&self, data: &Path, name: &str) -> std::io::Result<Option<Arc<SeatLock>>> {
        let mut held = self.0.lock().unwrap();
        if let Some(had) = held.locks.get(name) {
            return Ok(if had.sole { None } else { had.lock.upgrade() });
        }
        self.take(&mut held, data, (name, Seats::byte(name)), false)
    }

    /// The lock of the seat `name` for this one holder. None: another has it, here or not.
    pub fn sole(&self, data: &Path, name: &str) -> std::io::Result<Option<Arc<SeatLock>>> {
        let mut held = self.0.lock().unwrap();
        if held.locks.contains_key(name) {
            return Ok(None);
        }
        self.take(&mut held, data, (name, Seats::byte(name)), true)
    }

    /// Take a seat that nobody here has.
    fn take(
        &self,
        held: &mut Held,
        data: &Path,
        (name, byte): (&str, libc::off_t),
        sole: bool,
    ) -> std::io::Result<Option<Arc<SeatLock>>> {
        let leaving = held.leaving;
        let seats = held.seats(data)?;
        if !seats.take(byte)? {
            return Ok(None);
        }
        let own = if leaving {
            alone(data, name).map(|own| own.map(Some))
        } else {
            FileLock::is_free(&file(data, name)).map(|free| free.then_some(None))
        };
        match own {
            Ok(Some(own)) => Ok(Some(self.keep(held, name, Some(byte), own, sole))),
            other => {
                seats.release(byte)?;
                other.map(|_| None)
            }
        }
    }

    /// The lock `name` by a file of its own, as a tree has, shared with the turns there in this
    /// process. `take` takes the file where nobody here has it. None: it is not to be had.
    fn own(
        &self,
        data: &Path,
        name: &str,
        take: impl FnOnce(&Path) -> std::io::Result<Option<FileLock>>,
    ) -> std::io::Result<Option<Arc<SeatLock>>> {
        let mut held = self.0.lock().unwrap();
        if let Some(had) = held.locks.get(name) {
            return Ok(had.lock.upgrade());
        }
        let own = take(&file(data, name))?;
        Ok(own.map(|own| self.keep(&mut held, name, None, Some(own), false)))
    }

    fn keep(
        &self,
        held: &mut Held,
        name: &str,
        byte: Option<libc::off_t>,
        own: Option<FileLock>,
        sole: bool,
    ) -> Arc<SeatLock> {
        let lock = Arc::new(SeatLock {
            name: name.into(),
            of: self.0.clone(),
            byte,
            file: Mutex::new(own),
            served: AtomicBool::new(false),
            turns: Default::default(),
        });
        let entry = Entry {
            lock: Arc::downgrade(&lock),
            sole,
        };
        held.locks.insert(name.into(), entry);
        lock
    }

    /// Before `bridge.lock` goes: take the own file of each seat that is still here, and
    /// from now on of each that is taken, for a next bridge that knows only those.
    pub fn leave(&self) -> std::io::Result<()> {
        let (data, locks) = {
            let mut held = self.0.lock().unwrap();
            held.leaving = true;
            let Some(seats) = &held.seats else {
                return Ok(());
            };
            let locks = held.locks.values().filter_map(|had| had.lock.upgrade());
            (seats.data.clone(), locks.collect::<Vec<_>>())
        };
        // Not under the lock above, which the last holder of a seat takes as it goes.
        for lock in locks {
            let mut own = lock.file.lock().unwrap();
            if own.is_none() {
                let taken = alone(&data, &lock.name)?;
                let taken = taken.ok_or_else(|| {
                    std::io::Error::other(format!("another has the file of {}", lock.name))
                })?;
                *own = Some(taken);
            }
        }
        Ok(())
    }

    /// The hold of a turn of `user` in the tree `tree`. None: another bridge has a turn there,
    /// somebody has the tree alone, or a claim is being freed that the turn could meet.
    pub fn turn(&self, data: &Path, tree: &str, user: &str) -> std::io::Result<Option<TurnLock>> {
        let Some(_tree) = self.own(data, tree, FileLock::try_shared)? else {
            return Ok(None);
        };
        // Until the turn is in its user's file.
        let Some(_admits) = FileLock::try_shared(&file(data, &admits(tree)))? else {
            return Ok(None);
        };
        let Some(_turns) = self.own(data, &format!("{tree}.turns"), FileLock::try_exclusive)?
        else {
            return Ok(None);
        };
        let Some(user) = self.own(data, &format!("{user}.user"), FileLock::try_exclusive)? else {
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

    /// Whether another process has the lock of the seat `name`, or one here that does not
    /// share it.
    pub fn elsewhere(&self, data: &Path, name: &str) -> std::io::Result<bool> {
        let mut held = self.0.lock().unwrap();
        if let Some(had) = held.locks.get(name) {
            return Ok(had.sole);
        }
        Ok(
            !held.seats(data)?.is_free(Seats::byte(name))?
                || !FileLock::is_free(&file(data, name))?,
        )
    }
}

/// The lock of the tree `key` for this one holder. None: another has it, here or not.
pub fn alone(data: &Path, key: &str) -> std::io::Result<Option<FileLock>> {
    FileLock::try_exclusive(&file(data, key))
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
        // What shares it keeps it from the other process, and not from this one.
        drop(serving);
        assert!(one.sole(d.path(), "desk").unwrap().is_none());
        assert!(two.sole(d.path(), "desk").unwrap().is_none());
        assert!(two.serve(d.path(), "desk").unwrap().is_none());
        drop(one.serve(d.path(), "desk").unwrap().expect("not served"));
        drop(shared);
        assert!(two.serve(d.path(), "desk").unwrap().is_some());
        assert!(!one.elsewhere(d.path(), "desk").unwrap());
        // What sweeps an old reader shares the seat with nobody.
        let sole = one.sole(d.path(), "desk").unwrap().expect("free");
        assert!(one.share(d.path(), "desk").unwrap().is_none());
        assert!(one.elsewhere(d.path(), "desk").unwrap());
        assert!(two.share(d.path(), "desk").unwrap().is_none());
        drop(sole);
        assert!(one.share(d.path(), "desk").unwrap().is_some());
    }
    /// The files below `data` that this process has open.
    #[cfg(target_os = "linux")]
    fn open_below(data: &Path) -> usize {
        let data = data.canonicalize().unwrap();
        let open = std::fs::read_dir("/proc/self/fd").unwrap();
        let open = open.filter_map(|fd| std::fs::read_link(fd.ok()?.path()).ok());
        open.filter(|path| path.starts_with(&data)).count()
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn many_seats_have_one_open_file_and_each_tree_its_own() {
        let d = tempfile::tempdir().unwrap();
        let (one, two) = (SeatLocks::default(), SeatLocks::default());
        let name = |n: usize| format!("worker.impl.demo.{n}");
        let take = |n| one.share(d.path(), &name(n)).unwrap().expect("free");
        let mut seats: Vec<_> = (0..200).map(take).collect();
        assert_eq!(open_below(d.path()), 1);
        let turn = |user| {
            one.turn(d.path(), "host=demo=1", user)
                .unwrap()
                .expect("free")
        };
        // The tree's, `.turns` and the user's.
        let write = turn("host=demo=1=write");
        assert_eq!(open_below(d.path()), 4);
        let read = turn("host=demo=1=read-review");
        assert_eq!(open_below(d.path()), 5, "one for each further user");
        drop((write, read));
        assert_eq!(open_below(d.path()), 1);
        // Each is a lock of its own all the same.
        drop(seats.remove(7));
        for n in 0..200 {
            assert_eq!(two.elsewhere(d.path(), &name(n)).unwrap(), n != 7, "{n}");
        }
        let _seventh = two.share(d.path(), &name(7)).unwrap().expect("free");
        assert!(one.share(d.path(), &name(7)).unwrap().is_none());
        // A try that fails leaves what the others have.
        assert!(two.share(d.path(), &name(8)).unwrap().is_none());
        assert!(two.elsewhere(d.path(), &name(8)).unwrap());
    }
    #[test]
    fn a_tree_is_for_the_turns_here_or_for_one_that_has_it_alone() {
        let d = tempfile::tempdir().unwrap();
        let (one, two) = (SeatLocks::default(), SeatLocks::default());
        let key = "host=demo=12";
        let turn = |locks: &SeatLocks| locks.turn(d.path(), key, "host=demo=12=write").unwrap();
        let first = turn(&one).expect("free");
        let next = turn(&one).expect("shared");
        drop(first);
        assert!(alone(d.path(), key).unwrap().is_none());
        assert!(turn(&two).is_none());
        drop(next);
        let _follow = alone(d.path(), key).unwrap().expect("free");
        assert!(turn(&one).is_none());
    }
    /// A bridge from before hgl-ai#8045 takes the seat's own file alone.
    #[test]
    fn an_older_bridge_and_this_one_never_have_a_seat_both() {
        let d = tempfile::tempdir().unwrap();
        let locks = SeatLocks::default();
        let older = || alone(d.path(), "desk").unwrap();
        // It leaves, and has the seat until its turn ends.
        let theirs = older().expect("free");
        assert!(locks.share(d.path(), "desk").unwrap().is_none());
        assert!(locks.elsewhere(d.path(), "desk").unwrap());
        drop(theirs);
        // The seat was not left taken by the try.
        assert!(!SeatLocks::default().elsewhere(d.path(), "desk").unwrap());
        let desk = locks.share(d.path(), "desk").unwrap().expect("free");
        // This one leaves, and the older one is next.
        locks.leave().unwrap();
        assert!(older().is_none());
        let late = locks.share(d.path(), "late").unwrap().expect("free");
        assert!(alone(d.path(), "late").unwrap().is_none());
        drop((desk, late));
        assert!(older().is_some());
    }
    #[test]
    fn a_bridge_cannot_leave_a_seat_whose_file_another_has() {
        let d = tempfile::tempdir().unwrap();
        let locks = SeatLocks::default();
        let _desk = locks.share(d.path(), "desk").unwrap().expect("free");
        let _theirs = alone(d.path(), "desk").unwrap().expect("free");
        assert!(locks.leave().is_err());
    }
    /// A fork shares the open file until it is another program.
    #[test]
    fn a_seat_is_let_go_despite_a_forked_copy() {
        let d = tempfile::tempdir().unwrap();
        let (one, two) = (SeatLocks::default(), SeatLocks::default());
        let desk = one.share(d.path(), "desk").unwrap().expect("free");
        let held = one.0.lock().unwrap();
        let _copy = held.seats.as_ref().unwrap().file.try_clone().unwrap();
        drop(held);
        drop(desk);
        assert!(two.share(d.path(), "desk").unwrap().is_some());
    }
    /// The second name waits, and nothing but the seat that has the byte lets it go.
    #[test]
    fn two_names_with_one_byte_never_have_it_both() {
        let d = tempfile::tempdir().unwrap();
        let (one, two) = (SeatLocks::default(), SeatLocks::default());
        let byte = Seats::byte("desk");
        let other = |locks: &SeatLocks| {
            let mut held = locks.0.lock().unwrap();
            locks.take(&mut held, d.path(), ("other", byte), false)
        };
        let desk = one.share(d.path(), "desk").unwrap().expect("free");
        assert!(other(&one).unwrap().is_none());
        assert!(
            !one.0
                .lock()
                .unwrap()
                .seats(d.path())
                .unwrap()
                .is_free(byte)
                .unwrap()
        );
        assert!(other(&two).unwrap().is_none());
        assert!(two.elsewhere(d.path(), "desk").unwrap());
        // A tree takes no byte, so it lets none go.
        let tree = one.own(d.path(), "host=demo=1", FileLock::try_shared);
        let tree = tree.unwrap().expect("free");
        assert!(tree.byte.is_none());
        drop(tree);
        assert!(two.share(d.path(), "desk").unwrap().is_none());
        drop(desk);
        let _other = other(&one).unwrap().expect("free");
        assert!(one.share(d.path(), "desk").unwrap().is_none());
        assert!(two.share(d.path(), "desk").unwrap().is_none());
    }
    /// It is part of what two versions agree on.
    #[test]
    fn the_byte_of_a_seat_stays_where_it_is() {
        let at = Seats::byte;
        assert_eq!(at("desk"), 1_328_439_151_549_227_048);
        assert_eq!(at("worker.impl.demo.12"), 3_280_414_151_391_795_658);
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
