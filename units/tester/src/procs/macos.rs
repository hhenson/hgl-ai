//! One kernel-inherited Seatbelt profile per builder step. Parent links,
//! process groups, sessions and environment variables can all disappear.
//! Query two existing files. sandbox_check can report a denial for a
//! missing path even under an allowed directory. A normal builder-step
//! profile denies both files, an unconfined process allows both. Only
//! this step allows metadata on its lock and denies it on its record.
use super::{Process, get};
use std::collections::BTreeMap;
use std::ffi::{CStr, CString};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::{Duration, Instant};

#[link(name = "sandbox")]
unsafe extern "C" {
    fn sandbox_check(
        pid: libc::pid_t,
        op: *const libc::c_char,
        kind: libc::c_int,
        ...
    ) -> libc::c_int;
}

#[derive(Clone)]
pub struct StepTree {
    marker: CString,
    control: CString,
}

pub const MAX_INCOMPLETE: usize = 8;

/// A blind sweep with no live leader has nobody to signal. Start the
/// grace with the first actual target, then keep it across census gaps.
#[derive(Default)]
pub struct KillGrace(Option<Duration>);

impl KillGrace {
    pub fn started(&self) -> bool {
        self.0.is_some()
    }

    pub fn record(&mut self, elapsed: Duration, leader_live: bool, workers: usize) {
        if leader_live || workers != 0 {
            self.0.get_or_insert(elapsed);
        }
    }

    pub fn overdue(&self, elapsed: Duration) -> bool {
        self.0
            .is_some_and(|start| elapsed.saturating_sub(start) >= Duration::from_secs(5))
    }
}

/// The watchdog lost visibility. The caller must still prove the profile
/// empty before releasing its charge. Never include process data here.
#[derive(Debug, Default, thiserror::Error)]
#[error("incomplete step process or RSS census ({0:?})")]
pub struct IncompleteCensus(Vec<Gap>);

#[derive(Clone, Copy, Debug)]
pub enum Gap {
    EnumerationOrFiles(io::ErrorKind),
    NewProcess,
    Unpinned,
    ProfileQuery,
    IdentityChanged,
    WorkerRss,
    LeaderRss,
}

impl IncompleteCensus {
    pub fn sweep_error(&self) -> Option<io::ErrorKind> {
        self.0.iter().rev().find_map(|gap| match gap {
            Gap::EnumerationOrFiles(kind) => Some(*kind),
            _ => None,
        })
    }

    pub fn observe(
        &mut self,
        sample: &Sample,
        kill_overdue: bool,
        leader_live: bool,
    ) -> io::Result<Option<Self>> {
        // A lower bound can prove a survivor even when it cannot prove emptiness.
        if kill_overdue && (leader_live || !sample.members.is_empty()) {
            return Err(io::Error::other("step profile did not drain after KILL"));
        }
        if let Some(gap) = sample.gap {
            self.0.push(gap);
            if self.0.len() >= MAX_INCOMPLETE {
                return Ok(Some(std::mem::take(self)));
            }
        } else {
            self.0.clear();
        }
        Ok(None)
    }
}

pub struct Sample {
    pub members: Vec<Process>,
    pub rss: u64,
    pub(super) gap: Option<Gap>,
}

impl StepTree {
    pub fn new(marker: &Path, control: &Path) -> io::Result<Self> {
        let tree = Self {
            marker: CString::new(marker.as_os_str().as_bytes())?,
            control: CString::new(control.as_os_str().as_bytes())?,
        };
        tree.check_files()?;
        Ok(tree)
    }

    pub fn marker(&self) -> &Path {
        Path::new(std::ffi::OsStr::from_bytes(self.marker.to_bytes()))
    }

    fn check_files(&self) -> io::Result<()> {
        for name in [&self.marker, &self.control] {
            let path = Path::new(std::ffi::OsStr::from_bytes(name.to_bytes()));
            if !path.symlink_metadata()?.is_file() || !allows(std::process::id(), name)? {
                return Err(io::Error::other("builder cannot query step profile files"));
            }
        }
        Ok(())
    }

    fn contains(&self, pid: u32) -> io::Result<bool> {
        Ok(allows(pid, &self.marker)? && !allows(pid, &self.control)?)
    }

    /// Pin identities *before* the census used as evidence. A PID first
    /// seen during that census, replaced, or lost before classification
    /// invalidates it. Only a process already dead before the census can
    /// be skipped without checking its profile (it can no longer fork).
    /// Fork churn in the builder's other builds keeps adding PIDs, so the
    /// census is the first listing whose every PID was bound before it
    /// was taken ([`settle`], hgl-ai#2364).
    fn sweep(&self, leader: u32, gate: Option<(u32, u64)>) -> io::Result<Sample> {
        self.check_files()?;
        let (census, mut bound) = settle(leader, user_pids, |pid| {
            if let Some(birth) = super::imp::zombie_birth(pid) {
                Bound::Zombie(birth)
            } else if let Ok(process) = Process::open(pid) {
                Bound::Pinned(process)
            } else {
                Bound::Unbound
            }
        })?;
        let mut sample = Sample::new();
        for pid in census {
            if pid == leader {
                continue;
            }
            let binding = bound.remove(&pid);
            if let Some(Bound::Pinned(p)) = binding {
                // Recovery includes the recorded shell even if it had not
                // yet exec'd sandbox-exec when its supervisor died.
                let matched = match gate {
                    Some((id, token)) if id == pid => p.start_token().and_then(|current| {
                        if current == token {
                            Ok(true)
                        } else {
                            self.contains(pid)
                        }
                    }),
                    _ => self.contains(pid),
                };
                let rss = matches!(matched, Ok(true)).then(|| get(pid)).flatten();
                if matched.is_err() {
                    sample.gap = Some(Gap::ProfileQuery);
                } else if p.handle.still(pid).is_err() {
                    sample.gap = Some(Gap::IdentityChanged);
                } else if matches!(matched, Ok(true)) {
                    sample.members.push(p);
                    // get's BSD-only fallback has no task memory. Keep the
                    // pinned signal target even when we cannot measure it.
                    sample.add_rss(rss.map(|info| info.rss), Gap::WorkerRss);
                }
            } else {
                sample.gap = match binding {
                    Some(Bound::Zombie(birth)) if super::imp::zombie_birth(pid) == Some(birth) => {
                        continue;
                    }
                    Some(_) => Some(Gap::Unpinned),
                    None => Some(Gap::NewProcess),
                };
            }
        }
        // Missing inputs could hide a worker or misclassify the supervisor.
        // Reject that census before using either its signals or its emptiness.
        self.check_files()?;
        Ok(sample)
    }

    pub fn sample(&self, leader: u32) -> Sample {
        self.sweep(leader, None).unwrap_or_else(|e| Sample {
            gap: Some(Gap::EnumerationOrFiles(e.kind())),
            ..Sample::new()
        })
    }

    /// Verify the exact leader and worker of each of two concurrent
    /// builder-step profiles, including RSS and permission to signal.
    pub fn verify(&self, leader: u32, worker: u32) -> io::Result<()> {
        verification_sample(|| self.sweep(0, None))
            .and_then(|sample| sample.verify_pair(leader, worker))
            .map_err(|e| io::Error::other(format!("{e}: {}", self.diagnostics(leader, worker))))
    }

    /// Only the probe's own processes. Never print argv, environment or nonces.
    pub fn diagnostics(&self, leader: u32, worker: u32) -> String {
        let pids = user_pids();
        let mut report = format!(
            "uid census={:?} files={:?}",
            pids.as_ref().map(Vec::len),
            self.check_files()
        );
        for (role, pid) in [
            ("supervisor", std::process::id()),
            ("leader", leader),
            ("worker", worker),
        ] {
            use std::fmt::Write as _;
            let listed = pids.as_ref().map(|list| list.contains(&pid));
            let proc = get(pid);
            let token = Process::open(pid).and_then(|p| p.start_token());
            // SAFETY: a null operation with no filter queries confinement.
            let sandbox = unsafe { sandbox_check(pid as i32, std::ptr::null(), 0) };
            let marker = allows(pid, &self.marker);
            let control = allows(pid, &self.control);
            let _ = write!(
                report,
                "\n{role} pid={pid} listed={listed:?} process={proc:?} token={token:?} sandbox={sandbox} marker={marker:?} control={control:?}"
            );
        }
        report
    }

    /// The caller keeps the durable charge unless this returns success.
    pub fn recover(&self, gate: Option<(u32, u64)>) -> io::Result<usize> {
        let mut count = 0;
        let start = Instant::now();
        loop {
            let sample = self.sweep(0, gate)?;
            if sample.complete() && sample.members.is_empty() {
                return Ok(count);
            }
            count = count.max(sample.members.len());
            sample.signal(libc::SIGKILL);
            if start.elapsed() >= Duration::from_secs(5) {
                return Err(io::Error::other("cannot prove builder step profile empty"));
            }
            std::thread::sleep(crate::POLL);
        }
    }
}

fn allows(pid: u32, path: &CStr) -> io::Result<bool> {
    // SAFETY: F_PATH | NO_REPORT takes a single live NUL-terminated string.
    match unsafe {
        sandbox_check(
            pid as i32,
            c"file-read-metadata".as_ptr(),
            0x40000001,
            path.as_ptr(),
        )
    } {
        0 => Ok(true),
        1 => Ok(false),
        _ => Err(io::Error::last_os_error()),
    }
}

/// An outgoing build can fork or exit between the probe's two censuses.
/// Retry only incomplete observations. A complete mismatch is conclusive.
fn verification_sample(mut sweep: impl FnMut() -> io::Result<Sample>) -> io::Result<Sample> {
    for _ in 0..MAX_INCOMPLETE {
        let sample = sweep()?;
        if sample.complete() {
            return Ok(sample);
        }
    }
    Err(io::Error::other("incomplete builder profile census"))
}

impl Sample {
    fn new() -> Self {
        Self {
            members: Vec::new(),
            rss: 0,
            gap: None,
        }
    }

    pub fn complete(&self) -> bool {
        self.gap.is_none()
    }

    pub(super) fn verify_pair(&self, leader: u32, worker: u32) -> io::Result<()> {
        if !self.complete()
            || self.members.len() != 2
            || leader == worker
            || ![leader, worker]
                .iter()
                .all(|id| self.members.iter().any(|p| p.pid() == *id))
        {
            return Err(io::Error::other(format!(
                "cannot distinguish and measure builder step trees ({} matches, {} bytes)",
                self.members.len(),
                self.rss
            )));
        }
        // proc_signal_with_audittoken rejects signal zero (EINVAL). Both
        // canary shells ignore WINCH before announcing readiness. Only
        // exercise the pinned signal path after matching the exact pair.
        for p in &self.members {
            p.signal(libc::SIGWINCH).map_err(|e| {
                io::Error::other(format!("profile probe SIGWINCH to PID {}: {e}", p.pid()))
            })?;
        }
        Ok(())
    }

    pub fn add_rss(&mut self, rss: Option<u64>, gap: Gap) {
        if let Some(bytes) = rss.filter(|n| *n > 0) {
            self.rss = self.rss.saturating_add(bytes);
        } else {
            self.gap = Some(gap);
        }
    }

    pub fn signal(&self, signal: i32) {
        for p in &self.members {
            let _ = p.signal(signal);
        }
    }
}

/// How a listed PID was bound before the listing that classifies it.
enum Bound<P> {
    Pinned(P),
    /// Already exited: its birth, so a reused PID is not skipped.
    Zombie((u64, u64)),
    /// Gone before it could be pinned; the next round tries again.
    Unbound,
}

/// The census listing and the binding of each PID [`settle`] tried to pin.
type Settled<P> = (Vec<u32>, BTreeMap<u32, Bound<P>>);

/// Bind every listed PID except the leader, then list again, until a listing
/// holds only PIDs bound before it was taken: that listing is the census, and
/// every identity it classifies was pinned before it, as with a single pin
/// pass. A process forked between two listings is pinned in the next round
/// instead of invalidating the census, so the race window is one listing
/// rather than a whole classification pass. After [`MAX_INCOMPLETE`] rounds
/// the last listing is returned; its unbound PIDs are the caller's gaps.
fn settle<P>(
    leader: u32,
    mut list: impl FnMut() -> io::Result<Vec<u32>>,
    mut bind: impl FnMut(u32) -> Bound<P>,
) -> io::Result<Settled<P>> {
    let mut bound = BTreeMap::new();
    let ready = |bound: &BTreeMap<u32, Bound<P>>, pid: &u32| {
        *pid == leader || matches!(bound.get(pid), Some(Bound::Pinned(_) | Bound::Zombie(_)))
    };
    let mut listed = list()?;
    for _ in 0..MAX_INCOMPLETE {
        for &pid in &listed {
            if !ready(&bound, &pid) {
                bound.insert(pid, bind(pid));
            }
        }
        listed = list()?;
        if listed.iter().all(|pid| ready(&bound, pid)) {
            break;
        }
    }
    Ok((listed, bound))
}

/// Only this service account's processes. A short, truncated or failed
/// enumeration is not evidence of an empty tree.
fn user_pids() -> io::Result<Vec<u32>> {
    const PROC_UID_ONLY: u32 = 4;
    let mut pids = vec![0u32; 1024];
    loop {
        let bytes = std::mem::size_of_val(&pids[..]) as i32;
        // SAFETY: libproc writes at most bytes bytes into this pid buffer.
        let n = unsafe {
            libc::proc_listpids(
                PROC_UID_ONLY,
                libc::geteuid(),
                pids.as_mut_ptr().cast(),
                bytes,
            )
        };
        if n <= 0 || n % 4 != 0 || n > bytes {
            return Err(io::Error::other("cannot list builder processes"));
        }
        if n < bytes {
            pids.truncate(n as usize / 4);
            if !pids.contains(&std::process::id()) {
                return Err(io::Error::other("process list omits the builder"));
            }
            return Ok(pids);
        }
        if pids.len() >= 1 << 20 {
            return Err(io::Error::other("truncated builder process list"));
        }
        pids.resize(pids.len() * 2, 0);
    }
}
