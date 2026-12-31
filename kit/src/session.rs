//! Drain a private session across process groups. Adapted from cap's procs,
//! container and draining. Requires visibility of the child's whole session.
//! A process that creates a new session is outside this boundary.

use std::{
    collections::HashSet,
    io,
    time::{Duration, Instant},
};

#[cfg_attr(target_os = "linux", path = "session/linux.rs")]
#[cfg_attr(target_os = "macos", path = "session/macos.rs")]
mod imp;

/// Bound on the macOS pid list: far above `kern.maxproc`.
#[cfg(any(target_os = "macos", test))]
const MAX_PIDS: usize = 1 << 20;

/// The pids that `call` lists, as `proc_listallpids` does: it fills the buffer and returns
/// how many it wrote, or for an empty buffer how many there are. The caller itself is
/// always there, so 0 is a failure too: libproc returns it when the kernel refuses.
#[cfg(any(target_os = "macos", test))]
fn read_pids(mut call: impl FnMut(&mut [libc::pid_t]) -> libc::c_int) -> io::Result<Vec<u32>> {
    let mut count = |buf: &mut [libc::pid_t]| match usize::try_from(call(buf)) {
        Ok(n) if n > 0 => Ok(n),
        _ => {
            let e = io::Error::last_os_error();
            Err(io::Error::other(format!("cannot list processes: {e}")))
        }
    };
    // Room for processes started between the two calls; a full buffer is retried.
    let mut cap = (count(&mut [])? + 64).min(MAX_PIDS);
    loop {
        let mut buf = vec![0; cap];
        let got = count(&mut buf)?;
        if got < cap {
            buf.truncate(got);
            return Ok(buf
                .into_iter()
                .filter_map(|p| u32::try_from(p).ok())
                .filter(|p| *p > 0)
                .collect());
        }
        if cap == MAX_PIDS {
            return Err(io::Error::other("cannot list processes: too many"));
        }
        cap = (cap * 2).min(MAX_PIDS);
    }
}

// new-copy: exception: cap #7669, builder #7670 and tester #7671 move to this handle separately.
/// One process pinned by pidfd (Linux) or audit token (macOS).
pub struct Process {
    pid: u32,
    handle: imp::Handle,
}

impl Process {
    /// Bind to the process that has `pid` now. Fails when there is none
    /// or where the system offers no handle (Linux before 5.3).
    pub fn open(pid: u32) -> io::Result<Process> {
        if pid <= 1 || i32::try_from(pid).is_err() {
            return Err(io::Error::from_raw_os_error(libc::ESRCH));
        }
        Ok(Process {
            pid,
            handle: imp::Handle::open(pid)?,
        })
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Send `sig` to this process only, even if its PID has been reused.
    pub fn signal(&self, sig: libc::c_int) -> io::Result<()> {
        self.handle.signal(sig)
    }

    /// Check the identity after looking up the session by numeric PID.
    pub fn session(&self) -> io::Result<u32> {
        let sid = session_id(self.pid)?;
        self.handle.still(self.pid)?;
        Ok(sid)
    }
}

fn session_id(pid: u32) -> io::Result<u32> {
    // SAFETY: getsid reads no memory.
    let sid = unsafe { libc::getsid(pid as libc::pid_t) };
    u32::try_from(sid).map_err(|_| io::Error::last_os_error())
}

/// Pin a private session before waiting for the command. Keep the leader
/// unreaped until cleanup returns, including on cancellation. Both cleanup
/// and Drop block. Drop skips TERM and logs any failure to verify exit.
#[must_use]
pub struct Session {
    leader: Option<Process>,
    wait: Duration,
}

impl Session {
    /// The leader must have called setsid. Supply the budget for KILL and
    /// verification. A handle from before PID reuse cannot pin a new session.
    pub fn pin(leader: Process, wait: Duration) -> io::Result<Self> {
        if leader.session()? != leader.pid || session_id(0)? == leader.pid {
            return Err(io::Error::other("expected a separate session leader"));
        }
        Ok(Self {
            leader: Some(leader),
            wait,
        })
    }

    /// TERM once, then repeatedly KILL after grace. Only a complete scan
    /// with no live members succeeds. The budgets exclude a final scan.
    pub fn cleanup(mut self, grace: Duration) -> io::Result<()> {
        self.finish(grace)
    }

    fn finish(&mut self, grace: Duration) -> io::Result<()> {
        let Some(leader) = self.leader.take() else {
            return Ok(());
        };
        let start = Instant::now();
        let mut known = HashSet::new();
        drain(
            grace,
            self.wait,
            |sig| sweep(&leader, sig, &mut known),
            || start.elapsed(),
            std::thread::sleep,
        )
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Err(error) = self.finish(Duration::ZERO) {
            tracing::error!(%error, "could not verify session cleanup on drop");
        }
    }
}

// getsid is only a prefilter. Recheck membership through the pinned handle.
fn member(pid: u32, sid: u32) -> io::Result<Option<Process>> {
    match session_id(pid) {
        Ok(id) if id == sid => {}
        Ok(_) => return Ok(None),
        Err(e) if e.raw_os_error() == Some(libc::ESRCH) => return Ok(None),
        Err(e) => return Err(e),
    }
    let p = Process::open(pid)?;
    if p.session()? != sid || p.handle.exited()? {
        return Ok(None);
    }
    Ok(Some(p))
}

fn sweep(leader: &Process, sig: Option<i32>, known: &mut HashSet<u32>) -> io::Result<bool> {
    census(
        leader.pid,
        known,
        imp::pids,
        member,
        || leader.handle.held(leader.pid),
        |p| match sig {
            Some(s) => p.signal(s),
            None => Ok(()),
        },
    )
}

fn census<P>(
    sid: u32,
    known: &mut HashSet<u32>,
    mut list: impl FnMut() -> io::Result<Vec<u32>>,
    mut bind: impl FnMut(u32, u32) -> io::Result<Option<P>>,
    held: impl FnOnce() -> io::Result<()>,
    mut send: impl FnMut(&P) -> io::Result<()>,
) -> io::Result<bool> {
    let mut pids: HashSet<_> = list()?.into_iter().collect();
    if !pids.contains(&sid) {
        return Err(io::Error::other("session leader missing from process list"));
    }
    // Recheck previously seen members even if a later list omits them.
    // These PIDs are hints only. Bind every signal target afresh.
    pids.extend(known.drain());
    let mut members = Vec::new();
    let mut gap = None;
    for &pid in &pids {
        match bind(pid, sid) {
            Ok(Some(p)) => {
                known.insert(pid);
                members.push(p);
            }
            Ok(None) => {}
            Err(e) => {
                known.insert(pid);
                gap = Some(e);
            }
        }
    }
    // A parent could have forked and exited during the scan.
    if members.is_empty() && gap.is_none() && list()?.iter().any(|pid| !pids.contains(pid)) {
        return Err(io::Error::other(
            "process list changed during session cleanup",
        ));
    }
    // Only after all targets are pinned can the leader prove whose SID
    // they had. Never signal by numeric PID, even after a failed scan.
    held()?;
    for p in &members {
        if let Err(e) = send(p) {
            gap = Some(e);
        }
    }
    match gap {
        Some(e) => Err(e),
        None => Ok(members.is_empty()),
    }
}

fn drain(
    grace: Duration,
    wait: Duration,
    mut sweep: impl FnMut(Option<i32>) -> io::Result<bool>,
    elapsed: impl Fn() -> Duration,
    mut pause: impl FnMut(Duration),
) -> io::Result<()> {
    const POLL: Duration = Duration::from_millis(50);
    let mut term = true;
    while elapsed() < grace {
        if matches!(sweep(term.then_some(libc::SIGTERM)), Ok(true)) {
            return Ok(());
        }
        term = false;
        pause(POLL.min(grace.saturating_sub(elapsed())));
    }
    let since = elapsed();
    loop {
        if matches!(sweep(Some(libc::SIGKILL)), Ok(true)) {
            return Ok(());
        }
        let left = wait.saturating_sub(elapsed().saturating_sub(since));
        if left.is_zero() {
            return if sweep(None)? {
                Ok(())
            } else {
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "session member survived KILL",
                ))
            };
        }
        pause(POLL.min(left));
    }
}

#[cfg(test)]
mod pid_list {
    use super::*;

    /// [`read_pids`] over scripted answers: the return value, and the pids written. The
    /// sizes of the buffers it offered come with the result.
    fn read(script: &[(libc::c_int, &[libc::pid_t])]) -> (io::Result<Vec<u32>>, Vec<usize>) {
        let mut sizes = Vec::new();
        let list = read_pids(|buf| {
            let (n, pids) = script[sizes.len()];
            sizes.push(buf.len());
            buf[..pids.len()].copy_from_slice(pids);
            n
        });
        (list, sizes)
    }

    #[test]
    fn a_failure_of_either_call_is_an_error() {
        for failed in [-1, 0] {
            assert!(read(&[(failed, &[])]).0.is_err());
            let (list, sizes) = read(&[(2, &[]), (failed, &[])]);
            assert!(list.is_err());
            assert_eq!(sizes, [0, 66]);
        }
    }

    #[test]
    fn a_list_holds_the_live_pids_and_not_the_absent() {
        let (list, _) = read(&[(3, &[]), (3, &[0, 41, 42])]);
        assert_eq!(list.unwrap(), [41, 42]);
    }

    #[test]
    fn a_full_buffer_is_read_again_and_never_passes_for_a_whole_list() {
        let (list, sizes) = read(&[(1, &[]), (65, &[]), (1, &[42])]);
        assert_eq!(list.unwrap(), [42]);
        assert_eq!(sizes, [0, 65, 130]);
        let full = libc::c_int::try_from(MAX_PIDS).unwrap();
        assert!(read(&[(full, &[]), (full, &[])]).0.is_err());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn reused_leader_invalidates_every_target_before_delivery() {
        let generation = Cell::new(1);
        let result = census(
            7,
            &mut HashSet::new(),
            || Ok(vec![7, 8]),
            |pid, _| {
                if pid == 8 {
                    generation.set(2);
                }
                Ok(Some(pid))
            },
            || {
                if generation.get() == 1 {
                    Ok(())
                } else {
                    Err(io::Error::other("reused"))
                }
            },
            |_| panic!("signal to a replacement session"),
        );
        assert_eq!(result.unwrap_err().to_string(), "reused");
    }

    #[test]
    fn failed_binding_cannot_hide_a_survivor_or_spare_known_members() {
        let mut sent = Vec::new();
        let result = census(
            7,
            &mut HashSet::new(),
            || Ok(vec![7, 8]),
            |pid, _| match pid {
                7 => Ok(Some(pid)),
                _ => Err(io::ErrorKind::PermissionDenied.into()),
            },
            || Ok(()),
            |p| {
                sent.push(*p);
                Ok(())
            },
        );
        assert_eq!(sent, [7]);
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn a_member_omitted_from_the_next_list_is_checked_again() {
        let mut known = HashSet::from([8]);
        let empty = census(
            7,
            &mut known,
            || Ok(vec![7]),
            |pid, _| Ok((pid == 8).then_some(pid)),
            || Ok(()),
            |_| Ok(()),
        )
        .unwrap();
        assert!(!empty);
    }

    #[test]
    fn final_scan_must_prove_exit() {
        for end in [Ok(true), Ok(false), Err(io::ErrorKind::PermissionDenied)] {
            let now = Cell::new(Duration::ZERO);
            let mut sent = Vec::new();
            let result = drain(
                Duration::from_millis(10),
                Duration::from_millis(20),
                |sig| match sig {
                    Some(s) => {
                        sent.push(s);
                        Ok(false)
                    }
                    None => end.map_err(io::Error::from),
                },
                || now.get(),
                |d| now.set(now.get() + d),
            );
            assert_eq!(sent, [libc::SIGTERM, libc::SIGKILL, libc::SIGKILL]);
            assert_eq!(now.get(), Duration::from_millis(30));
            assert_eq!(
                result.err().map(|e| e.kind()),
                match end {
                    Ok(true) => None,
                    Ok(false) => Some(io::ErrorKind::TimedOut),
                    Err(e) => Some(e),
                }
            );
        }
    }
}
