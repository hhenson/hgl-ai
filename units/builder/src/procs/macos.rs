//! One kernel-inherited Seatbelt profile per builder step. Parent links,
//! process groups, sessions and environment variables can all disappear.
//! Query two existing files. sandbox_check can report a denial for a
//! missing path even under an allowed directory. A normal builder-step
//! profile denies both files, an unconfined process allows both. Only
//! this step allows metadata on its lock and denies it on its record.
use super::Process;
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

const MAX_INCOMPLETE: usize = 8;

/// The step's processes that one census found.
struct Sample {
    members: Vec<Process>,
    /// No process of the step can be missing from `members`.
    complete: bool,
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
    fn sweep(&self, gate: Option<(u32, u64)>) -> io::Result<Sample> {
        self.check_files()?;
        let (census, mut bound) = settle(user_pids, |pid| {
            if let Some(birth) = super::imp::zombie_birth(pid) {
                Bound::Zombie(birth)
            } else if let Ok(process) = Process::open(pid) {
                Bound::Pinned(process)
            } else {
                Bound::Unbound
            }
        })?;
        let mut sample = Sample {
            members: Vec::new(),
            complete: true,
        };
        for pid in census {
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
                if matched.is_err() || p.handle.still(pid).is_err() {
                    sample.complete = false;
                } else if matches!(matched, Ok(true)) {
                    sample.members.push(p);
                }
            } else {
                // An exited process can no longer fork. Any other could be the step's.
                sample.complete &= matches!(
                    binding,
                    Some(Bound::Zombie(birth)) if super::imp::zombie_birth(pid) == Some(birth)
                );
            }
        }
        // Missing inputs could hide a worker or misclassify the supervisor.
        // Reject that census before using either its signals or its emptiness.
        self.check_files()?;
        Ok(sample)
    }

    /// The caller keeps the durable charge unless this returns success.
    pub fn recover(&self, gate: Option<(u32, u64)>) -> io::Result<usize> {
        let mut count = 0;
        let start = Instant::now();
        loop {
            let sample = self.sweep(gate)?;
            if sample.complete && sample.members.is_empty() {
                return Ok(count);
            }
            count = count.max(sample.members.len());
            for p in &sample.members {
                let _ = p.signal(libc::SIGKILL);
            }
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

/// Whether this process is under a Seatbelt profile, where cap can apply no other.
#[cfg(all(test, feature = "integration"))]
pub(crate) fn is_confined() -> bool {
    // SAFETY: a null operation and no filter query membership for our own PID.
    match unsafe { sandbox_check(libc::getpid(), std::ptr::null(), 0) } {
        0 => false,
        1 => true,
        _ => panic!("{}", io::Error::last_os_error()),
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

/// Bind every listed PID, then list again, until a listing
/// holds only PIDs bound before it was taken: that listing is the census, and
/// every identity it classifies was pinned before it, as with a single pin
/// pass. A process forked between two listings is pinned in the next round
/// instead of invalidating the census, so the race window is one listing
/// rather than a whole classification pass. After [`MAX_INCOMPLETE`] rounds
/// the last listing is returned; its unbound PIDs are the caller's gaps.
fn settle<P>(
    mut list: impl FnMut() -> io::Result<Vec<u32>>,
    mut bind: impl FnMut(u32) -> Bound<P>,
) -> io::Result<Settled<P>> {
    let mut bound = BTreeMap::new();
    let ready = |bound: &BTreeMap<u32, Bound<P>>, pid: &u32| {
        matches!(bound.get(pid), Some(Bound::Pinned(_) | Bound::Zombie(_)))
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
            // PID 0 is the kernel's, never a step's.
            pids.retain(|pid| *pid != 0);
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
