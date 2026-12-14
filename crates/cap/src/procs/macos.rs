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

pub(crate) const MAX_INCOMPLETE: usize = 8;

#[derive(Default)]
pub(crate) struct Sample {
    pub members: Vec<Process>,
    pub rss: u64,
    pub complete: bool,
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
    fn sweep(&self, leader: u32, gate: Option<(u32, u64)>) -> io::Result<Sample> {
        self.check_files()?;
        let mut pinned = BTreeMap::new();
        let mut zombies = BTreeMap::new();
        for pid in user_pids()? {
            if pid != leader {
                if let Some(birth) = super::imp::zombie_birth(pid) {
                    zombies.insert(pid, birth);
                } else if let Ok(process) = Process::open(pid) {
                    pinned.insert(pid, process);
                }
            }
        }
        let mut sample = Sample {
            complete: true,
            ..Sample::default()
        };
        for pid in user_pids()? {
            if pid == leader {
                continue;
            }
            if let Some(p) = pinned.remove(&pid) {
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
                if matched.is_err() || p.handle.still(pid).is_err() {
                    sample.complete = false;
                } else if matches!(matched, Ok(true)) {
                    sample.members.push(p);
                    // get's BSD-only fallback has no task memory. Keep the
                    // pinned signal target even when we cannot measure it.
                    sample.add_rss(rss.map(|info| info.rss));
                }
            } else if !zombies
                .get(&pid)
                .is_some_and(|birth| super::imp::zombie_birth(pid) == Some(*birth))
            {
                sample.complete = false;
            }
        }
        // Missing inputs could hide a worker or misclassify the supervisor.
        // Reject that census before using either its signals or its emptiness.
        self.check_files()?;
        Ok(sample)
    }

    pub(crate) fn sample(&self, leader: u32) -> Sample {
        self.sweep(leader, None).unwrap_or_default()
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
            if sample.complete && sample.members.is_empty() {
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
        if sample.complete {
            return Ok(sample);
        }
    }
    Err(io::Error::other("incomplete builder profile census"))
}

impl Sample {
    pub(super) fn verify_pair(&self, leader: u32, worker: u32) -> io::Result<()> {
        if !self.complete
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

    pub(crate) fn add_rss(&mut self, rss: Option<u64>) {
        if let Some(bytes) = rss.filter(|n| *n > 0) {
            self.rss = self.rss.saturating_add(bytes);
        } else {
            self.complete = false;
        }
    }

    pub(crate) fn signal(&self, signal: i32) {
        for p in &self.members {
            let _ = p.signal(signal);
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "integration-tests")]
    #[test]
    fn missing_profile_files_never_prove_an_empty_tree() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let marker = root.join("step.lock");
        let control = root.join("step.json");
        assert!(StepTree::new(&marker, &control).is_err());
        std::fs::write(&marker, []).unwrap();
        std::fs::write(&control, []).unwrap();
        let tree = StepTree::new(&marker, &control).unwrap();
        // The supervisor sees both files and must never match its own step.
        let pid = std::process::id();
        assert!(user_pids().unwrap().contains(&pid));
        assert!(allows(pid, &tree.marker).unwrap());
        assert!(allows(pid, &tree.control).unwrap());
        assert!(!tree.contains(pid).unwrap());
        for path in [&marker, &control] {
            std::fs::remove_file(path).unwrap();
            assert!(!tree.sample(0).complete);
            assert!(tree.recover(None).is_err());
            std::fs::write(path, []).unwrap();
        }
    }

    #[test]
    fn probe_retries_incomplete_censuses_only_up_to_the_limit() {
        let mut attempts = 0;
        let sample = verification_sample(|| {
            attempts += 1;
            Ok(Sample {
                complete: attempts == 2,
                ..Sample::default()
            })
        })
        .unwrap();
        assert!(sample.complete);
        assert_eq!(attempts, 2);

        let mut attempts = 0;
        assert!(
            verification_sample(|| {
                attempts += 1;
                Ok(Sample::default())
            })
            .is_err()
        );
        assert_eq!(attempts, MAX_INCOMPLETE);
    }

    #[test]
    fn missing_task_data_is_not_a_zero_byte_process() {
        for rss in [None, Some(0)] {
            let mut sample = Sample {
                complete: true,
                ..Sample::default()
            };
            sample.add_rss(Some(100));
            sample.add_rss(rss);
            assert!(!sample.complete);
            assert_eq!(sample.rss, 100);
        }
    }
}
