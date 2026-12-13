//! One pool for the native builder service on the execution host. During a handover
//! each builder process's pool also counts the steps the lane's other processes on the
//! host hold, through their [`Ledger`]s (hgl-ai#1530), instead of waiting for them to end.
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

type Wake = Arc<dyn Fn() + Send + Sync>;

pub(crate) fn cores_per_build(cores: usize, slots: u32) -> usize {
    (cores / slots as usize).max(1)
}

#[derive(Default)]
struct State {
    reserved: u64,
    next_id: u64,
    // Idle builds can wait for a whole cap. A new arrival cannot spend bytes
    // accumulating for the oldest request.
    queue: VecDeque<(u64, u64)>,
    wakes: BTreeMap<u64, Wake>,
}

impl State {
    fn notify(&mut self) {
        for wake in std::mem::take(&mut self.wakes).into_values() {
            wake();
        }
    }
}

pub(crate) struct Host {
    pub total: u64,
    share: u64,
    cores_per_build: usize,
    revisions: BTreeMap<String, u64>,
    pub allows_slices: bool,
    state: Mutex<State>,
    /// What this pool holds beside the lane's other builder processes on the host.
    ledger: Option<Ledger>,
    #[cfg(test)]
    queued: std::sync::Condvar,
}

impl Host {
    pub fn native(
        gib: u32,
        slots: u32,
        revisions: BTreeMap<String, u64>,
        ledger: &std::path::Path,
    ) -> std::io::Result<Arc<Self>> {
        // SAFETY: sysconf reads immutable host properties and takes no pointers.
        let pages = unsafe { libc::sysconf(libc::_SC_PHYS_PAGES) };
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        let ram = u64::try_from(pages)
            .ok()
            .and_then(|p| p.checked_mul(u64::try_from(page_size).ok()?))
            .filter(|n| *n > 0)
            .ok_or_else(|| {
                std::io::Error::other("cannot determine physical memory for step admission")
            })?;
        // The configured budget is the operator's usable RAM after other
        // services and enclosing limits. Also leave at least 1/8 of physical RAM.
        let total = (u64::from(gib) << 30).min(ram - ram / 8);
        let cores = std::thread::available_parallelism()?.get();
        Ok(Self::with_ledger(
            total,
            cores,
            slots,
            revisions,
            hgl_ai_cap::container::step_slices_supported(),
            Some(Ledger::open(ledger)?),
        ))
    }

    #[cfg(test)]
    pub fn new(
        total: u64,
        cores: usize,
        slots: u32,
        revisions: BTreeMap<String, u64>,
        allows_slices: bool,
    ) -> Arc<Self> {
        Self::with_ledger(total, cores, slots, revisions, allows_slices, None)
    }

    pub(crate) fn with_ledger(
        total: u64,
        cores: usize,
        slots: u32,
        revisions: BTreeMap<String, u64>,
        allows_slices: bool,
        ledger: Option<Ledger>,
    ) -> Arc<Self> {
        assert!(total > 0 && slots > 0);
        Arc::new(Self {
            total,
            share: total / u64::from(slots),
            cores_per_build: cores_per_build(cores, slots),
            revisions,
            allows_slices,
            state: Mutex::default(),
            ledger,
            #[cfg(test)]
            queued: Default::default(),
        })
    }

    /// Bytes this pool may still reserve: its total less its own reservations and those
    /// the lane's other processes hold now. Call it under the ledger's gate. An error
    /// reading the ledger is no capacity: the caller reserves nothing (hgl-ai#1530).
    fn free(&self, state: &State) -> std::io::Result<u64> {
        let others = match &self.ledger {
            Some(ledger) => ledger.others()?,
            None => 0,
        };
        Ok(self
            .total
            .saturating_sub(state.reserved)
            .saturating_sub(others))
    }

    /// Whether a waiting build must look again on its own: another process's release
    /// wakes no waiter here.
    pub(crate) fn shared(&self) -> bool {
        self.ledger.is_some()
    }

    /// Rewrite this pool's record if its last write failed (hgl-ai#1530 r23): a pool that
    /// tore the write of its last release and then went idle would otherwise leave its
    /// peers stopped on that record until it reserved again. The lane calls this each
    /// heartbeat. A write that fails again leaves the record as it was, read as no
    /// capacity, and is tried again next time.
    pub(crate) fn repair(&self) -> std::io::Result<()> {
        let Some(ledger) = &self.ledger else {
            return Ok(());
        };
        if !ledger.stale.load(std::sync::atomic::Ordering::SeqCst) {
            return Ok(());
        }
        let state = self.state.lock().unwrap();
        let _gate = ledger.gate()?;
        ledger.publish(state.reserved)
    }

    #[cfg(test)]
    pub(super) fn wait_for_queued(&self) {
        let (state, _) = self
            .queued
            .wait_timeout_while(
                self.state.lock().unwrap(),
                std::time::Duration::from_secs(60),
                |s| s.queue.is_empty(),
            )
            .unwrap();
        assert!(!state.queue.is_empty(), "build never queued for its cap");
    }

    pub fn build(self: &Arc<Self>, repo: &str, revision: u64) -> BuildAdmission {
        let width = if self.allows_slices && self.revisions.get(repo) == Some(&revision) {
            (self.cores_per_build / 4).clamp(1, 8)
        } else {
            1
        };
        BuildAdmission {
            host: self.clone(),
            width,
        }
    }
}

/// Selected from the stored revision by the native lane. CLI runners and
/// proxy/container lanes have no policy and remain sequential.
#[derive(Clone)]
pub struct BuildAdmission {
    pub(super) host: Arc<Host>,
    pub(super) width: usize,
}

impl std::fmt::Debug for BuildAdmission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BuildAdmission")
            .field("pool_bytes", &self.host.total)
            .field("width", &self.width)
            .finish()
    }
}

impl BuildAdmission {
    /// A preparation command runs alone, before the scheduler starts the plan.
    pub(crate) fn provision(
        &self,
        bytes: u64,
        wait: &crate::exec::ResourceWait,
    ) -> Result<(Permit, usize, bool), String> {
        if bytes > self.host.total {
            return Err("SDK provisioning exceeds the builder memory pool".into());
        }
        let wake = wait.wake();
        let client = self.client(move || {
            let _ = wake.try_send(());
        });
        loop {
            wait.check()?;
            if let Some(permit) = client.take(bytes, true) {
                return Ok((
                    permit,
                    self.host.cores_per_build.min(4),
                    self.host.allows_slices,
                ));
            }
            wait.again()?;
        }
    }
    pub(super) fn fits_build(&self, used: u64, bytes: u64) -> bool {
        used == 0 || bytes <= self.host.share.saturating_sub(used)
    }

    pub(super) fn bound_jobs(&self, env: &mut Vec<(String, String)>) {
        let max = self.host.cores_per_build / self.width;
        for name in [
            "CARGO_BUILD_JOBS",
            "CMAKE_BUILD_PARALLEL_LEVEL",
            "RUST_TEST_THREADS",
        ] {
            let jobs = env
                .iter()
                .rev()
                .find(|(k, _)| k == name)
                .and_then(|(_, v)| v.parse::<usize>().ok())
                .filter(|n| *n > 0)
                .unwrap_or(max)
                .min(max);
            env.retain(|(k, _)| k != name);
            env.push((name.into(), jobs.to_string()));
        }
    }

    pub(super) fn client(&self, wake: impl Fn() + Send + Sync + 'static) -> Client {
        let mut state = self.host.state.lock().unwrap();
        let id = state.next_id;
        state.next_id += 1;
        Client {
            host: self.host.clone(),
            id,
            wake: Arc::new(wake),
        }
    }
}

pub(super) struct Client {
    host: Arc<Host>,
    id: u64,
    wake: Wake,
}

impl Client {
    /// A failed attempt subscribes to the next capacity change under the same
    /// lock. Only an idle build queues: a running build can backfill a smaller
    /// ready step without holding the FIFO head while waiting on itself.
    pub fn take(&self, bytes: u64, queue: bool) -> Option<Permit> {
        let mut state = self.host.state.lock().unwrap();
        if queue && !state.queue.iter().any(|&(id, _)| id == self.id) {
            state.queue.push_back((self.id, bytes));
            #[cfg(test)]
            self.host.queued.notify_all();
        }
        if state
            .queue
            .front()
            .is_some_and(|front| *front != (self.id, bytes))
        {
            state.wakes.insert(self.id, self.wake.clone());
            return None;
        }
        // Held from the check to the published reservation: two processes never both
        // count the same free bytes. Any ledger error grants nothing: the build looks
        // again on its next poll (hgl-ai#1530).
        let reserved = match self.host.ledger.as_ref() {
            Some(ledger) => match ledger.reserve(&state, bytes, || self.host.free(&state)) {
                Ok(granted) => granted,
                Err(e) => {
                    tracing::warn!(
                        "step pool ledger {}: {e}; no step admitted until it reads and writes again",
                        ledger.dir.display()
                    );
                    false
                }
            },
            None => self.host.free(&state).is_ok_and(|free| bytes <= free),
        };
        if !reserved {
            state.wakes.insert(self.id, self.wake.clone());
            return None;
        }
        state.reserved += bytes;
        state.wakes.remove(&self.id);
        if state.queue.pop_front().is_some() {
            state.notify();
        }
        Some(Permit {
            host: self.host.clone(),
            bytes,
        })
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let mut state = self.host.state.lock().unwrap();
        state.wakes.remove(&self.id);
        let head = state.queue.front().is_some_and(|&(id, _)| id == self.id);
        state.queue.retain(|&(id, _)| id != self.id);
        if head {
            state.notify();
        }
    }
}

pub(crate) struct Permit {
    host: Arc<Host>,
    bytes: u64,
}

impl Drop for Permit {
    fn drop(&mut self) {
        let mut state = self.host.state.lock().unwrap();
        state.reserved -= self.bytes;
        if let Some(ledger) = &self.host.ledger {
            // A release that is not written leaves the file saying more than this pool
            // holds (or nothing a reader can parse): the other pools admit less, never
            // more, until this pool's next reservation rewrites it.
            let written = ledger
                .gate()
                .and_then(|_gate| ledger.publish(state.reserved));
            if let Err(e) = written {
                ledger
                    .stale
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                tracing::warn!("step pool ledger {}: {e}", ledger.dir.display());
            }
        }
        state.notify();
    }
}

/// Prefix of a pool's ledger file in the lane's run registry (`<logs>.live`), beside the
/// run files, whose names are build ids.
const LEDGER_PREFIX: &str = ".pool.";
/// The registry's gate, shared with its job-directory updates.
const LEDGER_GATE: &str = ".gate";

/// The step reservations of one pool, published beside those of the lane's other builder
/// processes on this host (hgl-ai#1530). Each pool holds `<dir>/.pool.<pid>.<n>` with
/// `flock` and writes its reserved bytes there; a pool counts what the other held files
/// say. A file nobody holds was left by a process that is gone, and is removed. A process
/// without a ledger (no pool, or older than this) is not counted.
///
/// It fails closed: every check and every write is made under the registry's gate, and a
/// gate, directory, entry, read or parse error, or a held file that does not hold a
/// number, admits nothing. A reservation counts only once it is written.
///
/// A record is the count in decimal digits and a newline, the last byte written: a write
/// that stopped part way leaves a prefix without it, which no reader counts (hgl-ai#1530
/// r24), never a smaller number.
pub(crate) struct Ledger {
    dir: std::path::PathBuf,
    path: std::path::PathBuf,
    own: crate::lock::FileLock,
    /// The last write of this pool's count failed: its record may be torn or say more than
    /// it holds. The next reservation rewrites it first (hgl-ai#1530 r23).
    stale: std::sync::atomic::AtomicBool,
    /// Scripted write failures: each rewrite writes only the first byte of the record
    /// and then fails, as a full disk can part way.
    #[cfg(test)]
    fail_writes: std::sync::atomic::AtomicBool,
}

/// A pool's ledger record: its reserved bytes in decimal and a newline.
fn record(reserved: u64) -> Vec<u8> {
    format!("{reserved}\n").into_bytes()
}

/// The count a whole record holds; `None` for anything else, a write's prefix included.
fn parse_count(text: &str) -> Option<u64> {
    let digits = text.strip_suffix('\n')?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

impl Ledger {
    pub(crate) fn open(dir: &std::path::Path) -> std::io::Result<Ledger> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = dir.join(format!("{LEDGER_PREFIX}{}.{n}", std::process::id()));
        // Made, locked and written under the gate: no other pool reads it before it
        // holds a number, or takes it for stale before it is locked.
        let _gate = crate::lock::FileLock::lock(&dir.join(LEDGER_GATE))?;
        let own = crate::lock::FileLock::try_lock(&path)?
            .filter(|l| l.is_at(&path))
            .ok_or_else(|| {
                std::io::Error::other(format!("{} is held by another pool", path.display()))
            })?;
        own.rewrite(&record(0))?;
        Ok(Ledger {
            dir: dir.to_path_buf(),
            path,
            own,
            stale: Default::default(),
            #[cfg(test)]
            fail_writes: Default::default(),
        })
    }

    /// Order a check and its reservation against the other pools'.
    fn gate(&self) -> std::io::Result<crate::lock::FileLock> {
        crate::lock::FileLock::lock(&self.dir.join(LEDGER_GATE))
    }

    /// Under the gate: whether `bytes` more fit in what `free` reports, and if so this
    /// pool's reservations with them, written. `Ok(false)`: they do not fit. An error
    /// grants nothing; a failed write leaves the file saying what the pool held before
    /// if it can still be written, else nothing a reader can parse (no capacity).
    fn reserve(
        &self,
        state: &State,
        bytes: u64,
        free: impl FnOnce() -> std::io::Result<u64>,
    ) -> std::io::Result<bool> {
        let _gate = self.gate()?;
        // Its own record first: a torn one would stop every peer, and a peer's torn one
        // stops this check, so without this two torn pools would wait on each other.
        if self.stale.load(std::sync::atomic::Ordering::SeqCst) {
            self.publish(state.reserved)?;
        }
        if bytes > free()? {
            return Ok(false);
        }
        if let Err(e) = self.publish(state.reserved.saturating_add(bytes)) {
            let _ = self.publish(state.reserved);
            return Err(e);
        }
        Ok(true)
    }

    /// Write this pool's reserved bytes. Call it under the gate.
    fn publish(&self, reserved: u64) -> std::io::Result<()> {
        let written = self.write(reserved);
        self.stale
            .store(written.is_err(), std::sync::atomic::Ordering::SeqCst);
        written
    }

    fn write(&self, reserved: u64) -> std::io::Result<()> {
        #[cfg(test)]
        if self.fail_writes.load(std::sync::atomic::Ordering::SeqCst) {
            self.own.rewrite(&record(reserved)[..1])?;
            return Err(std::io::Error::other("scripted write failure"));
        }
        self.own.rewrite(&record(reserved))
    }

    /// The bytes the other pools hold now. Call it under the gate.
    fn others(&self) -> std::io::Result<u64> {
        let mut sum = 0u64;
        for entry in std::fs::read_dir(&self.dir)? {
            let entry = entry?;
            let path = entry.path();
            if path == self.path
                || !entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(LEDGER_PREFIX)
            {
                continue;
            }
            if let Some(stale) = crate::lock::FileLock::try_lock_existing(&path)? {
                if stale.is_at(&path) {
                    std::fs::remove_file(&path)?;
                }
                continue;
            }
            let held = match std::fs::read_to_string(&path) {
                Ok(text) => text,
                // Removed since it was listed: by its pool, which is gone and holds
                // nothing, or by another reader as stale.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            let bytes = parse_count(&held).ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "{} holds {:?}, not a byte count",
                        path.display(),
                        held.chars().take(32).collect::<String>()
                    ),
                )
            })?;
            sum = sum.saturating_add(bytes);
        }
        Ok(sum)
    }
}

impl Drop for Ledger {
    fn drop(&mut self) {
        if self.own.is_at(&self.path) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sdk_preparation_holds_a_step_permit_and_observes_cancellation() {
        let host = Host::new(100, 6, 2, BTreeMap::new(), true);
        let policy = host.build("demo", 1);
        let cancel = crate::exec::Cancel::default();
        let wait = crate::exec::ResourceWait::new(&cancel);
        let (permit, jobs, slices) = policy.provision(70, &wait).unwrap();
        assert_eq!(jobs, 3);
        assert!(slices);
        let client = policy.client(|| {});
        assert!(client.take(40, false).is_none());
        cancel.cancel();
        assert_eq!(
            policy.provision(40, &wait).err().as_deref(),
            Some("stopped")
        );
        drop(permit);
        assert!(client.take(40, false).is_some());
    }

    #[test]
    fn full_caps_accumulate_for_the_oldest_idle_build() {
        let host = Host::new(100, 64, 4, BTreeMap::from([("demo".into(), 7)]), true);
        let policy = host.build("demo", 7);
        assert_eq!(policy.width, 4);
        assert_eq!(host.build("demo", 8).width, 1);
        assert_eq!(host.build("other", 7).width, 1);
        let session = Host::new(100, 64, 4, BTreeMap::from([("demo".into(), 7)]), false);
        assert_eq!(session.build("demo", 7).width, 1);
        let first = policy.client(|| {});
        let second = policy.client(|| {});
        let third = policy.client(|| {});
        let p = first.take(60, true).unwrap();
        assert!(second.take(70, true).is_none());
        assert!(third.take(65, true).is_none());
        assert!(first.take(5, false).is_none());
        drop(p);
        assert!(third.take(65, false).is_none());
        let p = second.take(70, false).unwrap();
        assert!(third.take(65, true).is_none());
        drop(p);
        assert!(third.take(65, false).is_some());
    }

    /// hgl-ai#1530: the outgoing and incoming builders of a handover each have a pool on
    /// one registry. Each counts what the other holds, in both directions, and what the
    /// other released; a pool that is gone counts for nothing, nor does a file nobody holds.
    #[test]
    fn pools_on_one_registry_count_each_others_reservations() {
        let dir = tempfile::tempdir().unwrap();
        let pool = |dir: &std::path::Path| {
            Host::with_ledger(
                100,
                8,
                2,
                BTreeMap::new(),
                false,
                Some(Ledger::open(dir).unwrap()),
            )
        };
        let (outgoing, incoming) = (pool(dir.path()), pool(dir.path()));
        assert!(outgoing.shared() && !Host::new(100, 8, 2, BTreeMap::new(), false).shared());
        let old = outgoing.build("demo", 1).client(|| {});
        let new = incoming.build("demo", 1).client(|| {});
        let held = old.take(60, false).unwrap();
        assert!(
            new.take(50, false).is_none(),
            "60 of 100 are the outgoing pool's"
        );
        let small = new.take(40, false).unwrap();
        assert!(
            old.take(1, false).is_none(),
            "and the incoming pool's 40 count there"
        );
        drop(held);
        let big = new.take(50, false).expect("released bytes are free again");
        drop((small, big));
        assert_eq!(outgoing.free(&outgoing.state.lock().unwrap()).unwrap(), 100);

        // A stale file (its process gone) is removed and counts for nothing.
        let stale = dir.path().join(format!("{LEDGER_PREFIX}1.99"));
        std::fs::write(&stale, "70\n").unwrap();
        assert!(new.take(100, false).is_some());
        assert!(!stale.exists());
        drop(outgoing);
        drop(old);
        let left: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.starts_with(LEDGER_PREFIX))
            .collect();
        assert_eq!(left.len(), 1, "only the live pool's file: {left:?}");
    }

    fn shared_pool(dir: &std::path::Path) -> Arc<Host> {
        Host::with_ledger(
            100,
            8,
            2,
            BTreeMap::new(),
            false,
            Some(Ledger::open(dir).unwrap()),
        )
    }

    /// hgl-ai#1530 r24: the registry's gate cannot be taken. No pool checks or writes
    /// without it, so none admits a step; once it can be taken again, they do.
    #[test]
    fn a_pool_admits_nothing_without_the_gate() {
        let dir = tempfile::tempdir().unwrap();
        let pool = shared_pool(dir.path());
        let client = pool.build("demo", 1).client(|| {});
        let gate = dir.path().join(LEDGER_GATE);
        std::fs::remove_file(&gate).unwrap();
        std::fs::create_dir(&gate).unwrap();
        assert!(client.take(1, false).is_none(), "no gate, no step");
        std::fs::remove_dir(&gate).unwrap();
        assert!(client.take(1, false).is_some());
    }

    /// hgl-ai#1530 r24: another pool's file that cannot be read, or that holds no byte
    /// count (torn, garbage), is no capacity, never zero.
    #[test]
    fn an_unreadable_or_malformed_ledger_entry_admits_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let pool = shared_pool(dir.path());
        let client = pool.build("demo", 1).client(|| {});

        // Held by a live pool, and not a number.
        let held = dir.path().join(format!("{LEDGER_PREFIX}1.1"));
        let lock = crate::lock::FileLock::try_lock(&held).unwrap().unwrap();
        for text in [
            "",
            "lots\n",
            "-5\n",
            "+5\n",
            "99",
            "9 9\n",
            "18446744073709551616\n",
        ] {
            lock.rewrite(text.as_bytes()).unwrap();
            assert!(
                client.take(1, false).is_none(),
                "{text:?} counted as nothing"
            );
        }
        lock.rewrite(b"99\n").unwrap();
        assert!(client.take(2, false).is_none(), "99 of 100 held elsewhere");
        let one = client.take(1, false).expect("1 byte is free");
        drop((one, lock));

        // An entry that cannot be opened.
        let odd = dir.path().join(format!("{LEDGER_PREFIX}2.2"));
        std::fs::create_dir(&odd).unwrap();
        assert!(client.take(1, false).is_none(), "an unreadable entry");
        std::fs::remove_dir(&odd).unwrap();
        assert!(client.take(1, false).is_some());
    }

    /// hgl-ai#1530 r24: a pool whose write fails (truncated first, as on a full disk)
    /// grants no permit, and the other pool, finding the file empty, admits nothing
    /// either. Once writes succeed, the next reservation is written and both admit
    /// against it. A release that cannot be written leaves the others admitting less.
    #[test]
    fn a_reservation_counts_only_once_it_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let (outgoing, incoming) = (shared_pool(dir.path()), shared_pool(dir.path()));
        let old = outgoing.build("demo", 1).client(|| {});
        let new = incoming.build("demo", 1).client(|| {});
        let fail = |pool: &Host, on: bool| {
            pool.ledger
                .as_ref()
                .unwrap()
                .fail_writes
                .store(on, std::sync::atomic::Ordering::SeqCst);
        };

        fail(&outgoing, true);
        assert!(old.take(60, false).is_none(), "not written, not granted");
        assert_eq!(outgoing.state.lock().unwrap().reserved, 0);
        assert!(new.take(1, false).is_none(), "a torn record is no capacity");

        fail(&outgoing, false);
        let held = old.take(60, false).expect("written now");
        assert!(new.take(41, false).is_none());
        let small = new.take(40, false).unwrap();

        // The release cannot be written: the file is left torn, so no capacity.
        fail(&outgoing, true);
        drop(held);
        drop(small);
        assert!(
            new.take(41, false).is_none(),
            "the others admit less, never more"
        );
        fail(&outgoing, false);
        let again = old
            .take(10, false)
            .expect("its next reservation rewrites it");
        assert!(new.take(90, false).is_some());
        drop(again);
    }

    /// hgl-ai#1530 r24: a write that stops part way leaves a numeric prefix of the record
    /// (`6` of `60\n`). No reader counts it as a smaller reservation: after a release
    /// written part way, and after a failed reservation whose restore is written part
    /// way, the other pool admits nothing until a whole record is written again.
    #[test]
    fn a_partly_written_record_is_never_a_smaller_count() {
        let dir = tempfile::tempdir().unwrap();
        let (outgoing, incoming) = (shared_pool(dir.path()), shared_pool(dir.path()));
        let old = outgoing.build("demo", 1).client(|| {});
        let new = incoming.build("demo", 1).client(|| {});
        let ledger = outgoing.ledger.as_ref().unwrap();
        let fail = |on: bool| {
            ledger
                .fail_writes
                .store(on, std::sync::atomic::Ordering::SeqCst)
        };
        let on_disk = || std::fs::read_to_string(&ledger.path).unwrap();

        // A release written part way: 60 still held, the file says "6".
        let held = old.take(60, false).unwrap();
        let more = old.take(15, false).unwrap();
        fail(true);
        drop(more);
        assert_eq!(on_disk(), "6");
        assert!(
            new.take(1, false).is_none(),
            "a prefix counts as no capacity"
        );
        fail(false);
        let one = old.take(1, false).expect("a whole record again");
        assert_eq!(on_disk(), "61\n");
        drop(one);
        let p = new.take(40, false).expect("40 of 100 are free");
        drop(p);

        // A reservation that fails, and whose restore of 60 also stops part way.
        fail(true);
        assert!(old.take(15, false).is_none());
        assert_eq!(outgoing.state.lock().unwrap().reserved, 60);
        assert_eq!(on_disk(), "6");
        assert!(
            new.take(1, false).is_none(),
            "a prefix counts as no capacity"
        );
        fail(false);
        let one = old.take(1, false).expect("a whole record again");
        assert!(new.take(40, false).is_none(), "61 held there");
        assert!(new.take(39, false).is_some());
        drop((one, held));
    }

    /// hgl-ai#1530 r23 (Forge 7719): both pools' last releases are written part way, so
    /// each pool's record is torn and each check stops on the other's. Once writes work
    /// again, a pool's next reservation rewrites its own record before it reads its
    /// peer's, so the two recover instead of waiting on each other for ever.
    #[test]
    fn two_torn_pools_recover_once_writes_work() {
        let dir = tempfile::tempdir().unwrap();
        let (outgoing, incoming) = (shared_pool(dir.path()), shared_pool(dir.path()));
        let old = outgoing.build("demo", 1).client(|| {});
        let new = incoming.build("demo", 1).client(|| {});
        let fail = |pool: &Host, on: bool| {
            pool.ledger
                .as_ref()
                .unwrap()
                .fail_writes
                .store(on, std::sync::atomic::Ordering::SeqCst)
        };
        let on_disk =
            |pool: &Host| std::fs::read_to_string(&pool.ledger.as_ref().unwrap().path).unwrap();

        let (a, b) = (old.take(30, false).unwrap(), new.take(20, false).unwrap());
        fail(&outgoing, true);
        fail(&incoming, true);
        drop(a);
        drop(b);
        assert_eq!(
            (on_disk(&outgoing), on_disk(&incoming)),
            ("0".into(), "0".into())
        );
        fail(&outgoing, false);
        fail(&incoming, false);

        // The first pool to try rewrites its own record, then stops on its peer's.
        assert!(
            old.take(1, false).is_none(),
            "its peer's record is still torn"
        );
        assert_eq!(on_disk(&outgoing), "0\n");
        // The peer rewrites its own, finds the first whole, and admits.
        let p = new.take(60, false).expect("the peer recovers");
        assert_eq!(on_disk(&incoming), "60\n");
        // And the first admits against it.
        assert!(old.take(41, false).is_none(), "60 held by the peer");
        let q = old.take(40, false).expect("the first recovers");
        drop((p, q));
    }

    /// hgl-ai#1530 r23 (Forge, a3cfb444): the outgoing pool tears the write of its last
    /// release and goes idle; it never reserves again. Only the blocked peer retries:
    /// its checks keep stopping on the torn record, until the idle owner's heartbeat
    /// repair rewrites the count it holds (0), after which the peer admits. A repair while
    /// writes still fail changes nothing, and one with nothing to repair writes nothing.
    #[test]
    fn an_idle_pool_repairs_its_torn_record_for_a_waiting_peer() {
        let dir = tempfile::tempdir().unwrap();
        let (outgoing, incoming) = (shared_pool(dir.path()), shared_pool(dir.path()));
        let old = outgoing.build("demo", 1).client(|| {});
        let new = incoming.build("demo", 1).client(|| {});
        let ledger = outgoing.ledger.as_ref().unwrap();
        let fail = |on: bool| {
            ledger
                .fail_writes
                .store(on, std::sync::atomic::Ordering::SeqCst)
        };
        let on_disk = || std::fs::read_to_string(&ledger.path).unwrap();

        let last = old.take(70, false).unwrap();
        fail(true);
        drop(last);
        drop(old);
        assert_eq!(on_disk(), "0");
        assert!(outgoing.repair().is_err(), "writes still fail");
        fail(false);
        for _ in 0..3 {
            assert!(
                new.take(1, false).is_none(),
                "only the peer retries: still torn"
            );
        }
        outgoing.repair().unwrap();
        assert_eq!(on_disk(), "0\n");
        let all = new
            .take(100, false)
            .expect("the peer admits after the repair");
        let before = std::fs::metadata(&ledger.path).unwrap().modified().unwrap();
        outgoing.repair().unwrap();
        assert_eq!(on_disk(), "0\n", "nothing to repair");
        assert_eq!(
            std::fs::metadata(&ledger.path).unwrap().modified().unwrap(),
            before
        );
        drop(all);
    }
}
