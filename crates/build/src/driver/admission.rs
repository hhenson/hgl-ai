//! One pool for the native builder service on the execution host. During a handover
//! each builder process's pool also counts the steps the lane's other processes on the
//! host hold, through their [`Ledger`]s (hgl-ai#1530), instead of waiting for them to end.
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

type Wake = Arc<dyn Fn() + Send + Sync>;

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
            cores_per_build: (cores / slots as usize).max(1),
            revisions,
            allows_slices,
            state: Mutex::default(),
            ledger,
            #[cfg(test)]
            queued: Default::default(),
        })
    }

    /// Bytes this pool may still reserve: its total less its own reservations and those
    /// the lane's other processes hold now. Call it under the ledger's gate.
    fn free(&self, state: &State) -> u64 {
        let others = self.ledger.as_ref().map_or(0, Ledger::others);
        self.total
            .saturating_sub(state.reserved)
            .saturating_sub(others)
    }

    /// Whether a waiting build must look again on its own: another process's release
    /// wakes no waiter here.
    pub(crate) fn shared(&self) -> bool {
        self.ledger.is_some()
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
    pub(super) fn fits_build(&self, used: u64, bytes: u64) -> bool {
        used == 0 || bytes <= self.host.share.saturating_sub(used)
    }

    pub(super) fn bound_jobs(&self, env: &mut Vec<(String, String)>) {
        let max = self.host.cores_per_build / self.width;
        for name in ["CARGO_BUILD_JOBS", "CMAKE_BUILD_PARALLEL_LEVEL"] {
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
        // Held from the check to the published reservation: two processes never both
        // count the same free bytes.
        let _gate = self.host.ledger.as_ref().map(Ledger::gate);
        if bytes > self.host.free(&state)
            || state
                .queue
                .front()
                .is_some_and(|front| *front != (self.id, bytes))
        {
            state.wakes.insert(self.id, self.wake.clone());
            return None;
        }
        state.reserved += bytes;
        if let Some(ledger) = &self.host.ledger {
            ledger.publish(state.reserved);
        }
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

pub(super) struct Permit {
    host: Arc<Host>,
    bytes: u64,
}

impl Drop for Permit {
    fn drop(&mut self) {
        let mut state = self.host.state.lock().unwrap();
        state.reserved -= self.bytes;
        if let Some(ledger) = &self.host.ledger {
            let _gate = ledger.gate();
            ledger.publish(state.reserved);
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
pub(crate) struct Ledger {
    dir: std::path::PathBuf,
    path: std::path::PathBuf,
    own: crate::lock::FileLock,
}

impl Ledger {
    pub(crate) fn open(dir: &std::path::Path) -> std::io::Result<Ledger> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = dir.join(format!("{LEDGER_PREFIX}{}.{n}", std::process::id()));
        // The name is this pool's alone. Another pool that found the new file before it
        // was locked takes it for stale and removes it: make it again.
        let mut tries = 0;
        let own = loop {
            match crate::lock::FileLock::try_lock(&path)? {
                Some(l) if l.is_at(&path) => break l,
                _ if tries < 100 => {
                    tries += 1;
                    std::thread::yield_now();
                }
                _ => {
                    return Err(std::io::Error::other(format!(
                        "{} is held by another pool",
                        path.display()
                    )));
                }
            }
        };
        own.rewrite(b"0\n")?;
        Ok(Ledger {
            dir: dir.to_path_buf(),
            path,
            own,
        })
    }

    /// Order a check and its reservation against the other pools'. `None` when the gate
    /// cannot be taken: the pool goes on with what it reads.
    fn gate(&self) -> Option<crate::lock::FileLock> {
        crate::lock::FileLock::lock(&self.dir.join(LEDGER_GATE)).ok()
    }

    fn publish(&self, reserved: u64) {
        let _ = self.own.rewrite(format!("{reserved}\n").as_bytes());
    }

    /// The bytes the other pools hold now.
    fn others(&self) -> u64 {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return 0;
        };
        let mut sum = 0u64;
        for entry in entries.flatten() {
            let path = entry.path();
            let ours = path == self.path;
            if ours
                || !entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(LEDGER_PREFIX)
            {
                continue;
            }
            match crate::lock::FileLock::try_lock_existing(&path) {
                Ok(Some(stale)) => {
                    if stale.is_at(&path) {
                        let _ = std::fs::remove_file(&path);
                    }
                }
                Ok(None) => {
                    let held = std::fs::read_to_string(&path).unwrap_or_default();
                    sum = sum.saturating_add(held.trim().parse().unwrap_or(0));
                }
                Err(_) => {}
            }
        }
        sum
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
        assert_eq!(outgoing.free(&outgoing.state.lock().unwrap()), 100);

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
}
