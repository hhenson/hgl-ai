//! One pool for the native builder service on the execution host. The lane
//! drains its predecessor before admitting builds against a new pool.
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
    #[cfg(test)]
    queued: std::sync::Condvar,
}

impl Host {
    pub fn native(
        gib: u32,
        slots: u32,
        revisions: BTreeMap<String, u64>,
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
        Ok(Self::new(
            total,
            cores,
            slots,
            revisions,
            hgl_ai_cap::container::step_slices_supported(),
        ))
    }

    pub fn new(
        total: u64,
        cores: usize,
        slots: u32,
        revisions: BTreeMap<String, u64>,
        allows_slices: bool,
    ) -> Arc<Self> {
        assert!(total > 0 && slots > 0);
        Arc::new(Self {
            total,
            share: total / u64::from(slots),
            cores_per_build: (cores / slots as usize).max(1),
            revisions,
            allows_slices,
            state: Mutex::default(),
            #[cfg(test)]
            queued: Default::default(),
        })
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
        if bytes > self.host.total - state.reserved
            || state
                .queue
                .front()
                .is_some_and(|front| *front != (self.id, bytes))
        {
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

pub(super) struct Permit {
    host: Arc<Host>,
    bytes: u64,
}

impl Drop for Permit {
    fn drop(&mut self) {
        let mut state = self.host.state.lock().unwrap();
        state.reserved -= self.bytes;
        state.notify();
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
}
