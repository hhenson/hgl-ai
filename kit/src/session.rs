//! Drain a private session across process groups. Adapted from cap's procs,
//! container and draining. Requires visibility of the child's whole session.
//! A process that creates a new session is outside this boundary.

use std::{
    collections::{HashMap, HashSet},
    io,
    time::{Duration, Instant},
};

#[cfg_attr(target_os = "linux", path = "session/linux.rs")]
#[cfg_attr(target_os = "macos", path = "session/macos.rs")]
mod imp;

/// Process IDs visible to this caller. Bind a fresh handle before signalling.
pub use imp::pids;
#[cfg(target_os = "macos")]
pub use imp::{bsd, task_info};

// new-copy: exception: cap #7669 will use pids and its bounded libproc reader here.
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

    /// TERM once per process, then repeatedly KILL after grace. Two complete
    /// empty scans verify exit. The budgets exclude a final verification.
    pub fn cleanup(mut self, grace: Duration) -> io::Result<()> {
        self.finish(grace)
    }

    fn finish(&mut self, grace: Duration) -> io::Result<()> {
        let Some(leader) = self.leader.take() else {
            return Ok(());
        };
        let start = Instant::now();
        let mut known = HashSet::new();
        let mut sent = HashMap::new();
        drain(
            grace,
            self.wait,
            |sig| {
                if sig != Some(libc::SIGTERM) {
                    sent.clear();
                }
                let result = census(
                    leader.pid,
                    &mut known,
                    pids,
                    member,
                    || leader.handle.held(leader.pid),
                    |p| match sig {
                        Some(libc::SIGTERM) => term_once(
                            &mut sent,
                            p.pid,
                            p,
                            |old, new| old.handle.same_process(&new.handle),
                            |target| target.signal(libc::SIGTERM),
                        ),
                        Some(s) => p.signal(s),
                        None => Ok(()),
                    },
                );
                sent.retain(|pid, _| known.contains(pid));
                result
            },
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

// Retain the actual handle only after delivery. An unsuccessful scan or send
// leaves the next sweep free to try again within the original grace.
fn term_once<P>(
    sent: &mut HashMap<u32, P>,
    pid: u32,
    current: P,
    same: impl FnOnce(&P, &P) -> io::Result<bool>,
    send: impl FnOnce(&P) -> io::Result<()>,
) -> io::Result<()> {
    if let Some(old) = sent.get(&pid)
        && same(old, &current)?
    {
        return Ok(());
    }
    send(&current)?;
    sent.insert(pid, current);
    Ok(())
}

fn census<P>(
    sid: u32,
    known: &mut HashSet<u32>,
    mut list: impl FnMut() -> io::Result<Vec<u32>>,
    mut bind: impl FnMut(u32, u32) -> io::Result<Option<P>>,
    held: impl FnOnce() -> io::Result<()>,
    mut send: impl FnMut(P) -> io::Result<()>,
) -> io::Result<bool> {
    let mut members = Vec::new();
    let mut gap = None;
    // A parent can fork into a PID already inspected and exit before we
    // reach it. After an empty pass, bind again from scratch, even for
    // unchanged numbers. A new unrelated process is harmless.
    for _ in 0..2 {
        let mut ids = list()?;
        if !ids.contains(&sid) {
            return Err(io::Error::other("session leader missing from process list"));
        }
        // Also check members omitted by the listing. Never trust a cached PID.
        for pid in &ids {
            known.remove(pid);
        }
        ids.extend(known.drain());
        for pid in ids {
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
        if !members.is_empty() || gap.is_some() {
            break;
        }
    }
    // Only after all targets are pinned can the leader prove whose SID
    // they had. Never signal by numeric PID, even after a failed scan.
    held()?;
    let empty = members.is_empty();
    for p in members {
        if let Err(e) = send(p) {
            gap = Some(e);
        }
    }
    match gap {
        Some(e) => Err(e),
        None => Ok(empty),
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
    while elapsed() < grace {
        if matches!(sweep(Some(libc::SIGTERM)), Ok(true)) {
            return Ok(());
        }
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

// new-copy: exception: cap #7669 will retire its pid_list tests with the reader.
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
                sent.push(p);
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
    fn child_reuses_an_unrelated_pid_before_its_parent_is_checked() {
        let mut lists = [vec![7, 8, 9], vec![7, 8]].into_iter();
        let mut child = false;
        let mut sent = Vec::new();
        let empty = census(
            7,
            &mut HashSet::new(),
            || Ok(lists.next().unwrap()),
            |pid, _| {
                match pid {
                    8 if child => return Ok(Some("new child")),
                    8 => {
                        // The unrelated process exits and 9 forks into 8.
                        child = true;
                    }
                    9 => assert!(child), // The parent has now exited too.
                    _ => {}
                }
                Ok(None)
            },
            || Ok(()),
            |p| {
                sent.push(p);
                Ok(())
            },
        )
        .unwrap();
        assert!(!empty);
        assert_eq!(sent, ["new child"]);
    }

    #[test]
    fn unrelated_launches_do_not_block_verification() {
        let mut lists = [vec![7, 8], vec![7, 9]].into_iter();
        let mut checked = Vec::new();
        let empty = census(
            7,
            &mut HashSet::new(),
            || Ok(lists.next().unwrap()),
            |pid, _| {
                checked.push(pid);
                Ok(None::<()>)
            },
            || Ok(()),
            |_| panic!("unrelated process"),
        )
        .unwrap();
        assert!(empty);
        assert_eq!(checked, [7, 8, 7, 9]);
    }

    #[test]
    fn grace_retries_failed_scans_and_sends_once_per_identity() {
        let now = Cell::new(Duration::ZERO);
        let mut known = HashSet::new();
        let mut sent = HashMap::new();
        let mut attempts = Vec::new();
        let mut round = 0;
        drain(
            Duration::from_secs(1),
            Duration::ZERO,
            |sig| {
                assert_eq!(sig, Some(libc::SIGTERM));
                round += 1;
                census(
                    7,
                    &mut known,
                    || {
                        if round == 1 {
                            Err(io::Error::other("list"))
                        } else {
                            Ok(vec![7, 8, 9])
                        }
                    },
                    |pid, _| {
                        Ok(match pid {
                            8 if round < 6 => Some((pid, 1)),
                            9 if round < 5 => Some((pid, 2)),
                            9 if round == 5 => Some((pid, 3)),
                            _ => None,
                        })
                    },
                    || {
                        if round == 2 {
                            Err(io::Error::other("leader"))
                        } else {
                            Ok(())
                        }
                    },
                    |p| {
                        term_once(
                            &mut sent,
                            p.0,
                            p,
                            |a, b| Ok(a == b),
                            |p| {
                                attempts.push((round, *p));
                                if round == 3 && p.0 == 9 {
                                    Err(io::Error::other("signal"))
                                } else {
                                    Ok(())
                                }
                            },
                        )
                    },
                )
            },
            || now.get(),
            |d| now.set(now.get() + d),
        )
        .unwrap();
        assert_eq!(
            attempts,
            [(3, (8, 1)), (3, (9, 2)), (4, (9, 2)), (5, (9, 3))]
        );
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
