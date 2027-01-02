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

#[cfg(any(test, target_os = "macos"))]
mod darwin;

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

    /// Read by numeric PID and verify that it still belongs to this process
    /// before returning the value. Use a read-only callback that does not
    /// publish observations before this check. Callback errors pass through.
    pub fn read_checked<T>(&self, read: impl FnOnce(u32) -> io::Result<T>) -> io::Result<T> {
        let value = read(self.pid)?;
        self.handle.still(self.pid)?;
        Ok(value)
    }

    /// Return the Darwin unique process ID captured at open after verifying the handle.
    #[cfg(target_os = "macos")]
    pub fn start_token(&self) -> io::Result<u64> {
        self.handle.start_token()
    }

    /// Check the identity after looking up the session by numeric PID.
    pub fn session(&self) -> io::Result<u32> {
        self.read_checked(session_id)
    }
}

fn session_id(pid: u32) -> io::Result<u32> {
    // SAFETY: getsid reads no memory.
    let sid = unsafe { libc::getsid(pid as libc::pid_t) };
    u32::try_from(sid).map_err(|_| io::Error::last_os_error())
}

#[cfg(all(test, feature = "integration", target_os = "linux"))]
mod process_integration {
    use super::*;
    use std::process::{Command, Stdio};

    #[test]
    fn checked_read_rejects_a_live_pid_paired_with_a_reaped_handle() {
        let mut child = Command::new("sh")
            .args(["-c", "read -r line"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let bound = Process::open(child.id());
        drop(child.stdin.take());
        child.wait().unwrap();

        // Model PID reuse without waiting for the allocator to wrap.
        let mut bound = bound.unwrap();
        bound.pid = std::process::id();
        let mut observed_sid = None;
        let read = bound.read_checked(|pid| {
            let sid = session_id(pid)?;
            observed_sid = Some(sid);
            Ok(sid)
        });
        assert_eq!(observed_sid, Some(session_id(bound.pid).unwrap()));
        assert_eq!(read.unwrap_err().raw_os_error(), Some(libc::ESRCH));
        assert_eq!(
            bound.signal(0).unwrap_err().raw_os_error(),
            Some(libc::ESRCH)
        );
    }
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
        cleanup_session(leader.pid, grace, self.wait, || {
            leader.handle.held(leader.pid)
        })
    }

    /// Drain a private Darwin session whose leader exited before it could
    /// be pinned. The caller must own the child, know it called setsid and
    /// keep it unreaped throughout this blocking call, including on retries.
    /// A zombie no longer reliably answers getsid. Its reserved PID keeps
    /// another session from taking that SID. The caller reaps after success.
    #[cfg(target_os = "macos")]
    pub fn cleanup_unreaped(pid: u32, grace: Duration, wait: Duration) -> io::Result<()> {
        if pid <= 1 || i32::try_from(pid).is_err() || session_id(0)? == pid {
            return Err(io::Error::other("expected a separate session leader"));
        }
        let held = darwin::reserve(|| imp::child_birth(pid))?;
        cleanup_session(pid, grace, wait, held)
    }
}

fn cleanup_session(
    sid: u32,
    grace: Duration,
    wait: Duration,
    held: impl Fn() -> io::Result<()>,
) -> io::Result<()> {
    let start = Instant::now();
    let mut known = HashSet::new();
    let mut sent = HashMap::new();
    drain(
        grace,
        wait,
        |sig| {
            if sig != Some(libc::SIGTERM) {
                sent.clear();
            }
            let mut delivered = Vec::new();
            let result = census(
                PASSES,
                sid,
                &mut known,
                imp::lists(),
                |entry, verifying| member(entry, sid, &mut sent, verifying),
                &held,
                |p| {
                    if let Some(s) = sig {
                        p.signal(s)?;
                        if s == libc::SIGTERM {
                            delivered.push((p.pid, p));
                        }
                    }
                    Ok(())
                },
            );
            sent.retain(|pid, _| known.contains(pid));
            sent.extend(delivered);
            result
        },
        || start.elapsed(),
        std::thread::sleep,
    )
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Err(error) = self.finish(Duration::ZERO) {
            tracing::error!(%error, "could not verify session cleanup on drop");
        }
    }
}

#[derive(Clone, Copy)]
struct Entry {
    pid: u32,
    identity: Option<u128>,
    zombie: bool,
    #[cfg(any(target_os = "macos", test))]
    before: Option<u128>,
    // A zombie already before the listing.
    #[cfg(any(target_os = "macos", test))]
    dead_before: bool,
}

impl Entry {
    fn unidentified(pid: u32) -> Self {
        Self {
            pid,
            identity: None,
            zombie: false,
            #[cfg(any(target_os = "macos", test))]
            before: None,
            #[cfg(any(target_os = "macos", test))]
            dead_before: false,
        }
    }
}

/// The entries of one pass. Each is produced after the one before it was
/// inspected, so that few exit in between.
struct Listing<'a>(Box<dyn Iterator<Item = io::Result<Entry>> + 'a>);

impl From<Vec<Entry>> for Listing<'_> {
    fn from(entries: Vec<Entry>) -> Self {
        Self(Box::new(entries.into_iter().map(Ok)))
    }
}

enum Seen<P> {
    // Outside now. It may have called setsid since enumeration.
    Outside,
    // The listed identity inherited an unrelated session.
    Inherited,
    Missing,
    NewlyDead,
    // Dead before the listing, which then has all that it forked.
    #[cfg(any(target_os = "macos", test))]
    DeadBefore,
    Delivered,
    Live(P),
}

// Test a successful TERM's handle before allocating another descriptor.
// Drop a stale handle before opening the replacement, even at capacity.
fn reuse_or_open<P>(
    sent: &mut HashMap<u32, P>,
    pid: u32,
    current: impl FnOnce(&P) -> io::Result<bool>,
    open: impl FnOnce() -> io::Result<Seen<P>>,
) -> io::Result<Seen<P>> {
    if let Some(old) = sent.get(&pid)
        && current(old)?
    {
        return Ok(Seen::Delivered);
    }
    sent.remove(&pid);
    open()
}

fn outside<P>(pid: u32, sid: u32, unchanged: impl FnOnce() -> bool) -> Seen<P> {
    // A process can only change sessions by becoming a session leader.
    // A nonleader's inherited SID covers enumeration if it was the listed process.
    if sid != pid && unchanged() {
        Seen::Inherited
    } else {
        Seen::Outside
    }
}

fn classify<P>(p: P, exited: impl FnOnce(&P) -> io::Result<bool>) -> io::Result<Seen<P>> {
    // The next pass checks the listing identity. Release zombie handles
    // now so enumeration still has a descriptor even for many zombies.
    if exited(&p)? {
        Ok(Seen::NewlyDead)
    } else {
        Ok(Seen::Live(p))
    }
}

fn dead<P>(entry: Entry) -> Seen<P> {
    match entry {
        #[cfg(any(target_os = "macos", test))]
        Entry {
            dead_before: true, ..
        } => Seen::DeadBefore,
        _ => Seen::NewlyDead,
    }
}

fn member(
    entry: Entry,
    sid: u32,
    sent: &mut HashMap<u32, Process>,
    verifying: bool,
) -> io::Result<Seen<Process>> {
    let pid = entry.pid;
    if entry.zombie {
        return Ok(dead(entry));
    }
    match session_id(pid) {
        Ok(id) if id == sid => {}
        Ok(id) => return Ok(outside(pid, id, || verifying && imp::unchanged(entry))),
        Err(e) if e.raw_os_error() == Some(libc::ESRCH) => {
            // Darwin can omit a zombie from getsid while libproc still lists it.
            #[cfg(target_os = "macos")]
            if imp::zombie(pid) {
                return Ok(Seen::NewlyDead);
            }
            return Ok(Seen::Missing);
        }
        Err(e) => return Err(e),
    }
    reuse_or_open(
        sent,
        pid,
        |old| old.handle.current(),
        || {
            let p = Process::open(pid)?;
            if p.session()? != sid {
                return Err(io::Error::other("session changed while binding process"));
            }
            classify(p, |p| p.handle.exited())
        },
    )
}

// On a busy host an unrelated process can exit between its listing and its
// inspection. Nothing then tells it from a member that forked and exited, so
// list again. On Linux at 8,000 forks a second about every other list needed
// that. An exit in each later pass leaves the sweep inconclusive.
const PASSES: usize = 16;

// Two passes at least. Each further one only replaces a pass that could not
// tell the session of some new process.
fn census<'a, P, L: Into<Listing<'a>>>(
    passes: usize,
    sid: u32,
    known: &mut HashSet<u32>,
    mut list: impl FnMut() -> io::Result<L>,
    mut bind: impl FnMut(Entry, bool) -> io::Result<Seen<P>>,
    held: impl FnOnce() -> io::Result<()>,
    mut send: impl FnMut(P) -> io::Result<()>,
) -> io::Result<bool> {
    let mut members = Vec::new();
    let mut gap = None;
    let mut delivered = false;
    // A dead process cannot fork. A process outside cannot join the pinned
    // session. Both facts cover the next listing only for the same identity.
    let mut settled = HashMap::new();
    for pass in 1..=passes {
        let verifying = pass > 1;
        let mut handoff = None;
        let Listing(entries) = list()?.into();
        // Also check members omitted by the listing. Never trust a cached PID.
        let mut omitted = std::mem::take(known);
        let mut leader = false;
        let mut inspect = |entry: Entry, listed: bool| {
            let Entry { pid, identity, .. } = entry;
            if verifying && identity.is_some() && settled.get(&pid) == identity.as_ref() {
                return;
            }
            let seen = match bind(entry, verifying) {
                Ok(Seen::Live(p)) => {
                    known.insert(pid);
                    members.push(p);
                    return;
                }
                Ok(Seen::Delivered) => {
                    known.insert(pid);
                    delivered = true;
                    return;
                }
                Ok(seen) => seen,
                Err(e) => {
                    known.insert(pid);
                    gap = Some(e);
                    return;
                }
            };
            if !matches!(seen, Seen::Missing)
                && let Some(id) = identity
            {
                settled.insert(pid, id);
            }
            // A listed process may have forked after enumeration. Only
            // another list can resolve that race, so a handoff in the last
            // pass needs a fresh sweep within the budget.
            let reason = match seen {
                _ if !verifying => return,
                Seen::Missing if !listed => return,
                Seen::Missing | Seen::NewlyDead => "process exited during session verification",
                Seen::Outside if identity.is_none() => {
                    "outside process identity unavailable during verification"
                }
                Seen::Outside => "outside process appeared or changed during verification",
                _ => return,
            };
            handoff = Some(io::Error::other(reason));
        };
        let mut failed = None;
        for entry in entries {
            match entry {
                Ok(entry) => {
                    leader |= entry.pid == sid;
                    omitted.remove(&entry.pid);
                    inspect(entry, true);
                }
                Err(e) => {
                    failed = Some(e);
                    break;
                }
            }
        }
        for pid in omitted {
            inspect(Entry::unidentified(pid), false);
        }
        if !leader && failed.is_none() {
            return Err(io::Error::other("session leader missing from process list"));
        }
        gap = failed.or(gap);
        if delivered || !members.is_empty() || gap.is_some() || pass == passes {
            gap = gap.or(handoff);
            break;
        }
        if verifying && handoff.is_none() {
            break;
        }
    }
    // Only after all targets are pinned can the leader prove whose SID
    // they had. Never signal by numeric PID, even after a failed scan.
    held()?;
    let empty = !delivered && members.is_empty();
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

    pub(super) fn entries(ids: &[u32]) -> Vec<Entry> {
        ids.iter()
            .map(|&pid| Entry {
                identity: Some(pid.into()),
                ..Entry::unidentified(pid)
            })
            .collect()
    }

    fn replacement(pid: u32) -> Vec<Entry> {
        let mut list = entries(&[7, pid]);
        list[1].identity = Some(100);
        list
    }

    #[test]
    fn reused_leader_invalidates_every_target_before_delivery() {
        let generation = Cell::new(1);
        let result = census(
            2,
            7,
            &mut HashSet::new(),
            || Ok(entries(&[7, 8])),
            |Entry { pid, .. }, _| {
                if pid == 8 {
                    generation.set(2);
                }
                Ok(Seen::Live(pid))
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
            2,
            7,
            &mut HashSet::new(),
            || Ok(entries(&[7, 8])),
            |Entry { pid, .. }, _| match pid {
                7 => Ok(Seen::Live(pid)),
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
            2,
            7,
            &mut known,
            || Ok(entries(&[7])),
            |Entry { pid, .. }, _| {
                Ok(if pid == 8 {
                    Seen::Live(pid)
                } else {
                    Seen::Outside
                })
            },
            || Ok(()),
            |_| Ok(()),
        )
        .unwrap();
        assert!(!empty);
    }

    #[test]
    fn child_reuses_an_unrelated_pid_before_its_parent_is_checked() {
        let mut lists = [entries(&[7, 8, 9]), replacement(8)].into_iter();
        let mut child = false;
        let mut sent = Vec::new();
        let empty = census(
            2,
            7,
            &mut HashSet::new(),
            || Ok(lists.next().unwrap()),
            |Entry { pid, .. }, _| {
                match pid {
                    8 if child => return Ok(Seen::Live("new child")),
                    8 => {
                        // The unrelated process exits and 9 forks into 8.
                        child = true;
                    }
                    9 => {
                        assert!(child);
                        return Ok(Seen::Missing);
                    }
                    _ => {}
                }
                Ok(Seen::Outside)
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
            2,
            7,
            &mut HashSet::new(),
            || Ok(entries(&lists.next().unwrap())),
            |Entry { pid, .. }, _| {
                checked.push(pid);
                Ok(outside::<()>(pid, 2, || true))
            },
            || Ok(()),
            |_| panic!("unrelated process"),
        )
        .unwrap();
        assert!(empty);
        assert_eq!(checked, [7, 8, 9]);
    }

    // A census of session 7 over `lists`, and the PIDs that it inspected and signalled.
    fn sweep(
        lists: &[&[u32]],
        mut inspect: impl FnMut(u32) -> Seen<u32>,
    ) -> (io::Result<bool>, Vec<u32>, Vec<u32>) {
        let (mut checked, mut sent) = (Vec::new(), Vec::new());
        let mut next = lists.iter();
        let result = census(
            lists.len(),
            7,
            &mut HashSet::new(),
            || Ok(entries(next.next().unwrap())),
            |Entry { pid, .. }, _| {
                if pid == 7 {
                    return Ok(Seen::NewlyDead);
                }
                checked.push(pid);
                Ok(inspect(pid))
            },
            || Ok(()),
            |pid| {
                sent.push(pid);
                Ok(())
            },
        );
        (result, checked, sent)
    }

    #[test]
    fn an_unrelated_exit_in_a_second_pass_only_needs_another_list() {
        // 10 and 11 exit before their inspection. 12 leads its own session
        // and 13 is a zombie: both can have forked, but only before the next
        // list. That one has nothing new, so the last is not read.
        let lists: [&[u32]; 5] = [
            &[7, 9],
            &[7, 9, 10],
            &[7, 9, 11, 12, 13],
            &[7, 9, 12, 13],
            &[],
        ];
        let (empty, checked, sent) = sweep(&lists, |pid| match pid {
            10 | 11 => Seen::Missing,
            13 => Seen::NewlyDead,
            _ => Seen::Outside,
        });
        assert!(empty.unwrap());
        assert_eq!(checked, [9, 10, 11, 12, 13]);
        assert!(sent.is_empty());
    }

    #[test]
    fn an_unrelated_exit_in_every_second_pass_leaves_the_sweep_to_be_repeated() {
        // A member can fork and exit at each of these PIDs just the same, so
        // the sweep proves nothing. The next one within the budget can.
        let fresh: Vec<[u32; 2]> = (100..115).map(|pid| [7, pid]).collect();
        let mut spoiled: Vec<&[u32]> = vec![&[7]];
        spoiled.extend(fresh.iter().map(|pids| &pids[..]));
        for (wait, clean) in [(0, false), (1, true)] {
            let now = Cell::new(Duration::ZERO);
            let mut sweeps = 0;
            let result = drain(
                Duration::ZERO,
                Duration::from_secs(wait),
                |_| {
                    sweeps += 1;
                    let lists: &[&[u32]] = if sweeps < 3 { &spoiled } else { &[&[7], &[7]] };
                    sweep(lists, |_| Seen::Missing).0
                },
                || now.get(),
                |d| now.set(now.get() + d),
            );
            if clean {
                result.unwrap();
                assert_eq!(sweeps, 3);
            } else {
                let error = result.unwrap_err().to_string();
                assert_eq!(error, "process exited during session verification");
            }
        }
    }

    #[test]
    fn a_handoff_at_any_pid_is_followed_or_leaves_a_gap() {
        let chains: [&[&[u32]]; 4] = [
            // 1000 was reserved before the first list and visible after it.
            &[&[7, 9], &[7, 1000]],
            // 500 was chosen with set_tid.
            &[&[7, 9], &[7, 500]],
            // 301 follows a wrap that failed launches hide from the cursor.
            &[&[7, 3999], &[7, 301]],
            // 2000 comes from either, and forks 1003 after its listing.
            &[&[7, 9], &[7, 1001], &[7, 2000], &[7, 1003]],
        ];
        for lists in chains {
            let last = lists.last().unwrap()[1];
            for left in [|| Seen::Missing, || Seen::NewlyDead, || Seen::Outside] {
                let (empty, _, sent) =
                    sweep(
                        lists,
                        |pid| {
                            if pid == last { Seen::Live(pid) } else { left() }
                        },
                    );
                assert!(!empty.unwrap());
                assert_eq!(sent, [last]);
                let (empty, _, sent) = sweep(lists, |_| left());
                assert!(empty.is_err());
                assert!(sent.is_empty());
            }
        }
    }

    #[test]
    fn successive_forks_leave_the_final_scan_unresolved() {
        for reused in [false, true] {
            for zombie in [false, true] {
                let first = if reused { vec![7, 10, 9] } else { vec![7, 9] };
                let mut lists = [entries(&first), replacement(10)].into_iter();
                let mut live = 9;
                let result = drain(
                    Duration::ZERO,
                    Duration::ZERO,
                    |sig| {
                        if sig.is_some() {
                            return Ok(false);
                        }
                        census(
                            2,
                            7,
                            &mut HashSet::new(),
                            || Ok(lists.next().unwrap()),
                            |Entry { pid, .. }, _| {
                                if pid != live {
                                    return Ok(Seen::<()>::Outside);
                                }
                                // Each parent forks after the list and exits before inspection.
                                live += 1;
                                Ok(if zombie {
                                    Seen::NewlyDead
                                } else {
                                    Seen::Missing
                                })
                            },
                            || Ok(()),
                            |_| panic!("no parent remained alive"),
                        )
                    },
                    || Duration::ZERO,
                    |_| panic!("no budget"),
                );
                assert_eq!(live, 11);
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("during session verification")
                );
            }
        }
    }

    #[test]
    fn outside_after_a_second_fork_does_not_prove_exit() {
        for reused in [false, true] {
            // An earlier, unrelated 10 can disappear before 9 forks into 10.
            let mut lists = [entries(&[7, 10, 9]), replacement(10)].into_iter();
            let mut live = 9;
            let result = census(
                2,
                7,
                &mut HashSet::new(),
                || Ok(lists.next().unwrap()),
                |entry, verifying| {
                    if entry.pid != live {
                        return Ok(Seen::<()>::Outside);
                    }
                    live += 1;
                    if !verifying {
                        return Ok(Seen::Missing);
                    }
                    // After forking 11, either 10 calls setsid, or an unrelated
                    // process inherits another SID and takes the number 10.
                    Ok(if reused {
                        outside(10, 2, || false)
                    } else {
                        outside(10, 10, || true)
                    })
                },
                || Ok(()),
                |_| panic!("cannot signal an outsider"),
            );
            assert_eq!(live, 11);
            assert!(result.is_err());
        }
    }

    #[test]
    fn zombie_checks_release_descriptors_for_the_verification_list() {
        let available = Cell::new(3usize);
        struct Fd<'a>(&'a Cell<usize>);
        impl Drop for Fd<'_> {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }
        let allocate = || {
            let left = available
                .get()
                .checked_sub(1)
                .ok_or_else(|| io::Error::from_raw_os_error(libc::EMFILE))?;
            available.set(left);
            Ok::<_, io::Error>(Fd(&available))
        };
        let mut lists = 0;
        let empty = census(
            2,
            7,
            &mut HashSet::new(),
            || {
                let _directory = allocate()?;
                lists += 1;
                Ok(entries(&[7, 8, 9]))
            },
            |_, _| classify(allocate()?, |_| Ok(true)),
            || Ok(()),
            |_| panic!("zombie"),
        )
        .unwrap();
        assert!(empty);
        assert_eq!(lists, 2);
    }

    #[test]
    fn three_descriptors_suffice_to_retry_the_third_member() {
        let mut sent = HashMap::new();
        let mut known = HashSet::new();
        let mut attempts = Vec::new();
        for round in 1..=2 {
            let mut available = 3 - sent.len();
            let mut delivered = Vec::new();
            let result = census(
                2,
                7,
                &mut known,
                || Ok(entries(&[7, 8, 9])),
                |Entry { pid, .. }, _| {
                    reuse_or_open(
                        &mut sent,
                        pid,
                        |_| Ok(true),
                        || {
                            if available == 0 {
                                return Err(io::Error::from_raw_os_error(libc::EMFILE));
                            }
                            available -= 1;
                            Ok(Seen::Live(pid))
                        },
                    )
                },
                || Ok(()),
                |pid| {
                    attempts.push(pid);
                    if round == 1 && pid == 9 {
                        return Err(io::ErrorKind::Interrupted.into());
                    }
                    delivered.push((pid, pid));
                    Ok(())
                },
            );
            sent.extend(delivered);
            if round == 1 {
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
            } else {
                assert!(!result.unwrap());
            }
        }
        assert_eq!(attempts, [7, 8, 9, 9]);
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
                let mut delivered = Vec::new();
                let result = census(
                    2,
                    7,
                    &mut known,
                    || {
                        if round == 1 {
                            Err(io::Error::other("list"))
                        } else {
                            Ok(entries(&[7, 8, 9]))
                        }
                    },
                    |Entry { pid, .. }, _| {
                        let identity = match pid {
                            8 if round < 6 => (pid, 1),
                            9 if round < 5 => (pid, 2),
                            9 if round == 5 => (pid, 3),
                            _ => return Ok(Seen::Outside),
                        };
                        reuse_or_open(
                            &mut sent,
                            pid,
                            |old| Ok(*old == identity),
                            || Ok(Seen::Live(identity)),
                        )
                    },
                    || {
                        if round == 2 {
                            Err(io::Error::other("leader"))
                        } else {
                            Ok(())
                        }
                    },
                    |p| {
                        attempts.push((round, p));
                        if round == 3 && p.0 == 9 {
                            return Err(io::Error::other("signal"));
                        }
                        delivered.push((p.0, p));
                        Ok(())
                    },
                );
                sent.extend(delivered);
                result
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
