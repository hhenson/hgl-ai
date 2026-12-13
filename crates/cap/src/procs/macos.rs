//! One kernel-inherited Seatbelt profile per builder step. Parent links,
//! process groups, sessions and environment variables can all disappear.
//! Query a pair of metadata decisions instead. No file is ever created.
//! A normal builder-step profile denies both names, an unconfined process
//! allows both. Only this step allows the first and denies the second.
use super::{Process, get};
use std::collections::BTreeMap;
use std::ffi::{CStr, CString};
use std::io;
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

pub struct StepTree {
    marker: CString,
}

pub(crate) const MAX_INCOMPLETE: usize = 8;

#[derive(Default)]
pub(crate) struct Sample {
    pub members: Vec<Process>,
    pub rss: u64,
    pub complete: bool,
}

impl StepTree {
    pub fn new(nonce: &str) -> io::Result<Self> {
        if !crate::container::valid_nonce(nonce) {
            return Err(io::Error::other("invalid step nonce"));
        }
        Ok(Self {
            marker: CString::new(format!("/.hgl-ai-step-{nonce}"))?,
        })
    }

    pub fn marker(&self) -> &str {
        self.marker.to_str().unwrap()
    }

    fn contains(&self, pid: u32) -> io::Result<bool> {
        let allows = |path: &CStr| {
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
        };
        Ok(allows(&self.marker)? && !allows(c"/.hgl-ai-step-control")?)
    }

    /// Pin identities *before* the census used as evidence. A PID first
    /// seen during that census, replaced, or lost before classification
    /// invalidates it. Only a process already dead before the census can
    /// be skipped without checking its profile (it can no longer fork).
    fn sweep(&self, leader: u32, gate: Option<(u32, u64)>) -> io::Result<Sample> {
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
        Ok(sample)
    }

    pub(crate) fn sample(&self, leader: u32) -> Sample {
        self.sweep(leader, None).unwrap_or_default()
    }

    /// Verify the exact leader and worker of each of two concurrent
    /// builder-step profiles, including RSS and permission to signal.
    pub fn verify(&self, leader: u32, worker: u32) -> io::Result<()> {
        let sample = verification_sample(|| self.sweep(0, None))?;
        if sample.members.len() != 2
            || leader == worker
            || ![leader, worker]
                .iter()
                .all(|id| sample.members.iter().any(|p| p.pid() == *id))
        {
            return Err(io::Error::other(
                "cannot distinguish and measure builder step trees",
            ));
        }
        for p in sample.members {
            p.signal(0)?;
        }
        Ok(())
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
