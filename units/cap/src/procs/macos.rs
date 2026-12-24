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

/// How long the counts after the leader's exit may stay incomplete. Forks in other
/// builds can spoil eight in a row within half a second (hgl-ai#4807). It outlasts the
/// default TERM grace, so leftovers that churn are killed and counted again first.
pub(crate) const EXIT_LIMIT: Duration = Duration::from_secs(15);

/// While the leader handles an interrupt or hangup, preserve that signal.
/// After its exit, or once TERM was requested, drain new workers on each sweep.
#[derive(Default)]
pub(crate) struct ProfileSignals {
    pub forwarded: bool,
    term: bool,
}

impl ProfileSignals {
    pub(crate) fn needs_term(&mut self, pending: &[i32], exited: bool) -> bool {
        self.forwarded |= !pending.is_empty();
        if pending.contains(&libc::SIGTERM) {
            self.term = true;
            // Forwarding itself delivers TERM to this sweep's members.
            return false;
        }
        exited || !self.forwarded || self.term
    }
}

/// A blind sweep with no live leader has nobody to signal. Start the
/// grace with the first actual target, then keep it across census gaps.
#[derive(Default)]
pub(crate) struct KillGrace(Option<Duration>);

impl KillGrace {
    pub(crate) fn started(&self) -> bool {
        self.0.is_some()
    }

    pub(crate) fn record(&mut self, elapsed: Duration, leader_live: bool, workers: usize) {
        if leader_live || workers != 0 {
            self.0.get_or_insert(elapsed);
        }
    }

    pub(crate) fn overdue(&self, elapsed: Duration) -> bool {
        self.0
            .is_some_and(|start| elapsed.saturating_sub(start) >= Duration::from_secs(5))
    }
}

/// The watchdog lost visibility. The caller must still prove the profile
/// empty before releasing its charge. Never include process data here.
#[derive(Debug, Default, thiserror::Error)]
#[error("incomplete step process or RSS census{} ({gaps:?})", for_limit(.limit))]
pub struct IncompleteCensus {
    /// The newest gaps since the last complete count, at most [`MAX_INCOMPLETE`].
    gaps: Vec<Gap>,
    /// How many there were, over any number.
    run: u32,
    /// The last complete count, from the step's start; at first the start itself.
    complete_at: Duration,
    /// The first count after the leader's exit.
    exited_at: Option<Duration>,
    stopping: bool,
    /// The limit that a running step reached.
    limit: Option<Duration>,
}

/// The figures for the census of a running step, read again at each count. A stop and
/// the leader's exit have their own.
#[derive(Clone, Copy, Debug)]
pub struct CensusFigures {
    /// The longest time without a complete count; `None` never stops the step for it.
    pub limit: Option<Duration>,
    /// How many incomplete counts in a row are repeated at once. The next ones keep to
    /// the ordinary interval, so a tree that always churns does not load a busy host.
    pub retries: u32,
}

fn for_limit(limit: &Option<Duration>) -> String {
    limit.map_or(String::new(), |t| format!(" for {} s", t.as_secs()))
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Gap {
    EnumerationOrFiles(io::ErrorKind),
    NewProcess,
    Unpinned,
    ProfileQuery,
    IdentityChanged,
    WorkerRss,
    LeaderRss,
}

impl IncompleteCensus {
    pub(crate) fn sweep_error(&self) -> Option<io::ErrorKind> {
        self.gaps.iter().rev().find_map(|gap| match gap {
            Gap::EnumerationOrFiles(kind) => Some(*kind),
            _ => None,
        })
    }

    /// A running command reached its limit; it was not a stop that lost the census.
    pub(crate) fn limited(&self) -> bool {
        self.limit.is_some()
    }

    /// The last count was incomplete and is to be repeated at once.
    pub(crate) fn repeat(&self, figures: CensusFigures) -> bool {
        (1..=figures.retries).contains(&self.run)
    }

    /// While the leader runs, an incomplete count is a lower bound that the memory
    /// cap still applies to: only `figures.limit` without a complete one loses the census
    /// (hgl-ai#3182). A stop, or the leader's exit, starts its own strict count of
    /// [`MAX_INCOMPLETE`]. After the exit that count must also have lasted for
    /// `figures.limit`, if there is one, since the exit or the last complete count.
    pub(crate) fn observe(
        &mut self,
        sample: &Sample,
        kill_overdue: bool,
        leader_live: bool,
        stopping: bool,
        now: Duration,
        figures: CensusFigures,
    ) -> io::Result<Option<Self>> {
        // A lower bound can prove a survivor even when it cannot prove emptiness.
        if kill_overdue && (leader_live || !sample.members.is_empty()) {
            return Err(io::Error::other("step profile did not drain after KILL"));
        }
        if !leader_live {
            self.exited_at.get_or_insert(now);
        }
        let Some(gap) = sample.gap else {
            *self = Self {
                complete_at: now,
                exited_at: self.exited_at,
                ..Self::default()
            };
            return Ok(None);
        };
        if self.stopping != stopping {
            *self = Self {
                stopping,
                complete_at: self.complete_at,
                exited_at: self.exited_at,
                ..Self::default()
            };
        }
        if self.gaps.len() == MAX_INCOMPLETE {
            self.gaps.remove(0);
        }
        self.gaps.push(gap);
        self.run = self.run.saturating_add(1);
        let lost = if stopping {
            let since = self.exited_at.map(|at| at.max(self.complete_at));
            let waited = since
                .zip(figures.limit)
                .is_none_or(|(since, limit)| now.saturating_sub(since) >= limit);
            self.gaps.len() == MAX_INCOMPLETE && waited
        } else {
            let blind = now.saturating_sub(self.complete_at);
            self.limit = figures.limit.filter(|t| blind >= *t);
            self.limit.is_some()
        };
        Ok(lost.then(|| std::mem::take(self)))
    }
}

pub(crate) struct Sample {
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

    pub(crate) fn sample(&self, leader: u32) -> Sample {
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

    pub(crate) fn complete(&self) -> bool {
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

    pub(crate) fn add_rss(&mut self, rss: Option<u64>, gap: Gap) {
        if let Some(bytes) = rss.filter(|n| *n > 0) {
            self.rss = self.rss.saturating_add(bytes);
        } else {
            self.gap = Some(gap);
        }
    }

    pub(crate) fn signal(&self, signal: i32) {
        for p in &self.members {
            let _ = p.signal(signal);
        }
    }

    /// `send` to the live leader (`None`) and to each member that `sent` does not hold.
    /// The leader is unreaped, so its pid alone names it.
    pub(crate) fn once(
        &self,
        sent: &mut super::SentOnce,
        leader: Option<u32>,
        send: impl Fn(Option<&Process>) -> bool,
    ) {
        if let Some(pid) = leader {
            sent.send(pid, None, || send(None));
        }
        for p in &self.members {
            sent.send(p.pid(), p.start_token().ok(), || send(Some(p)));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_term_resumes_after_leader_exit_or_forwarded_term() {
        for interrupt in [libc::SIGINT, libc::SIGHUP] {
            let mut signals = ProfileSignals::default();
            assert!(!signals.needs_term(&[interrupt], false));
            assert!(!signals.needs_term(&[], false));
            assert!(signals.needs_term(&[], true));
        }
        let mut signals = ProfileSignals::default();
        assert!(signals.needs_term(&[], false));
        assert!(!signals.needs_term(&[libc::SIGTERM], false));
        // A late worker appears after the forwarding sweep.
        assert!(signals.needs_term(&[], false));
        assert!(signals.needs_term(&[libc::SIGHUP], false));
        assert!(signals.needs_term(&[], true));
    }

    /// The cases behind the integration feature: the release build's integration step.
    #[cfg(feature = "integration")]
    mod integration {
        use super::*;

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
                assert!(!tree.sample(0).complete());
                assert!(tree.recover(None).is_err());
                std::fs::write(path, []).unwrap();
            }
        }

        fn child_with_missing_marker(
            cmd: &std::process::Command,
        ) -> (tempfile::TempDir, crate::CapChild) {
            use crate::{CapCommand, CapSpec};
            use std::process::Stdio;

            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let marker = root.join("step.lock");
            let control = root.join("step.json");
            std::fs::write(&marker, []).unwrap();
            std::fs::write(&control, []).unwrap();
            let tree = StepTree::new(&marker, &control).unwrap();
            std::fs::remove_file(&marker).unwrap();
            let mut child = CapCommand::new(CapSpec::new(1 << 30).with_address_limit(false), cmd)
                .container_session()
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            child.track_step(tree);
            (dir, child)
        }

        #[test]
        fn forwarded_int_and_hup_do_not_add_term_during_grace() {
            use std::io::{BufRead, BufReader};
            use std::sync::atomic::AtomicU32;

            for sig in [libc::SIGINT, libc::SIGHUP] {
                let (_dir, mut child) = child_with_missing_marker(
                    std::process::Command::new("sh")
                        .args(["-c", "trap '' INT HUP; echo ready; exec cat"]),
                );
                let mut ready = String::new();
                BufReader::new(child.take_stdout().unwrap())
                    .read_line(&mut ready)
                    .unwrap();
                assert_eq!(ready, "ready\n");
                let mut stdin = child.take_stdin();
                let mut first = true;
                let (out, _) = child
                    .supervise_profile(
                        Some(&AtomicU32::new(1 << sig)),
                        |_| false,
                        |_, _| {
                            // Release the reader on the sweep after signal delivery.
                            if !std::mem::take(&mut first) {
                                drop(stdin.take());
                            }
                            Sample::new()
                        },
                        || NO_LIMIT,
                        None,
                        || true,
                    )
                    .unwrap();
                assert!(out.forwarded && out.stopped && !out.killed);
                assert_eq!(out.command_status, 0);
            }
        }

        #[test]
        fn the_grace_sends_term_once() {
            use std::io::{BufRead, BufReader};
            use std::sync::atomic::AtomicU32;

            // Bash (dash leaves `read` at a signal) counts its TERMs and reports them as its status. The time
            // limit's TERM and a forwarded one are each followed by five more sweeps.
            for forwarded in [false, true] {
                let (_dir, mut child) =
                    child_with_missing_marker(std::process::Command::new("bash").args([
                        "-c",
                        r#"n=0; trap 'n=$((n+1))' TERM; echo ready
                        while :; do read -r x && break; [ $? -gt 128 ] || break; done
                        exit $n"#,
                    ]));
                let mut ready = String::new();
                BufReader::new(child.take_stdout().unwrap())
                    .read_line(&mut ready)
                    .unwrap();
                assert_eq!(ready, "ready\n");
                let mut stdin = child.take_stdin();
                let mut sweeps = 0;
                let signals = AtomicU32::new(if forwarded { 1 << libc::SIGTERM } else { 0 });
                let (out, _) = child
                    .supervise_profile(
                        Some(&signals),
                        |_| !forwarded,
                        |_, _| {
                            sweeps += 1;
                            if sweeps == 6 {
                                drop(stdin.take());
                            }
                            Sample::new()
                        },
                        || NO_LIMIT,
                        None,
                        || true,
                    )
                    .unwrap();
                assert_eq!((out.time_limit, out.forwarded), (!forwarded, forwarded));
                assert!(!out.killed, "{out:?}");
                assert_eq!(out.command_status, 1, "{out:?}");
            }
        }

        #[test]
        fn cleanup_gaps_preserve_established_memory_and_time_limits() {
            for timeout in [false, true] {
                let (_dir, mut child) =
                    child_with_missing_marker(&std::process::Command::new("cat"));
                child.exit_limit = Duration::ZERO;
                let mut first = true;
                let paused = std::cell::Cell::new(false);
                let mut removals = 0;
                let (out, _) = child
                    .supervise_profile(
                        None,
                        |_| timeout,
                        |tree, pid| {
                            if std::mem::take(&mut first) {
                                Sample {
                                    rss: if timeout { 1 } else { 2 << 30 },
                                    ..Sample::new()
                                }
                            } else if paused.get() {
                                Sample::new()
                            } else {
                                tree.sample(pid)
                            }
                        },
                        || NO_LIMIT,
                        Some(&mut |_| paused.set(true)),
                        || {
                            removals += 1;
                            removals == 2
                        },
                    )
                    .unwrap();
                assert!(paused.get());
                assert_eq!(removals, 2);
                assert_eq!(out.memory_limit, !timeout);
                assert_eq!(out.time_limit, timeout);
                assert_ne!(out.status, 0);
            }
        }

        #[test]
        fn lost_marker_keeps_the_waiter_until_reap_and_successful_retirement() {
            let (_dir, child) = child_with_missing_marker(&std::process::Command::new("cat"));
            let leader = child.id();
            let paused = std::cell::Cell::new(false);
            let mut attempts = 0;
            let error = child
                .supervise_profile(
                    None,
                    |_| false,
                    |tree, pid| {
                        // Script the complete census after recovery, independent of
                        // other same-UID processes forking on the test machine.
                        if paused.get() {
                            Sample::new()
                        } else {
                            tree.sample(pid)
                        }
                    },
                    // The time without a complete count is over at the first one.
                    || CensusFigures {
                        limit: Some(Duration::ZERO),
                        ..NO_LIMIT
                    },
                    Some(&mut |gap| {
                        assert_eq!(gap.sweep_error(), Some(io::ErrorKind::NotFound));
                        assert!(!crate::exited_unreaped(leader).unwrap());
                        paused.set(true);
                    }),
                    || {
                        assert!(paused.get());
                        assert_eq!(
                            crate::exited_unreaped(leader).unwrap_err().raw_os_error(),
                            Some(libc::ECHILD)
                        );
                        attempts += 1;
                        attempts == 2
                    },
                )
                .unwrap_err();
            assert!(error.get_ref().unwrap().is::<IncompleteCensus>());
            assert_eq!(attempts, 2);
        }

        /// As the `cap` command runs it, with nobody to tell of a lost census: the first
        /// count is incomplete and past the limit, the later ones are complete.
        fn lost_at_once(rss: u64, timeout: bool) -> io::Result<crate::CapOutcome> {
            let (_dir, child) = child_with_missing_marker(&std::process::Command::new("cat"));
            let mut first = true;
            child
                .supervise_profile(
                    None,
                    |_| timeout,
                    |_, _| {
                        if std::mem::take(&mut first) {
                            Sample {
                                rss,
                                ..gap(Gap::NewProcess)
                            }
                        } else {
                            Sample::new()
                        }
                    },
                    || CensusFigures {
                        limit: Some(Duration::ZERO),
                        ..NO_LIMIT
                    },
                    None,
                    || true,
                )
                .map(|(out, _)| out)
        }

        #[test]
        fn a_limit_found_by_the_count_that_loses_the_census_is_the_result() {
            for timeout in [false, true] {
                let out = lost_at_once(if timeout { 1 } else { 2 << 30 }, timeout).unwrap();
                assert_eq!((out.memory_limit, out.time_limit), (!timeout, timeout));
                assert_ne!(out.status, 0);
            }
            let error = lost_at_once(1, false).unwrap_err();
            assert!(error.get_ref().unwrap().is::<IncompleteCensus>());
        }

        /// A leader that has exited with 0 and is not reaped.
        fn exited_child() -> (tempfile::TempDir, crate::CapChild) {
            let (dir, mut child) = child_with_missing_marker(&std::process::Command::new("cat"));
            drop(child.take_stdin());
            let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::uninit();
            // SAFETY: waitid writes only to `info`; WNOWAIT leaves the child to reap.
            let rc = unsafe {
                libc::waitid(
                    libc::P_PID,
                    child.id(),
                    info.as_mut_ptr(),
                    libc::WEXITED | libc::WNOWAIT,
                )
            };
            assert_eq!(rc, 0);
            (dir, child)
        }

        #[test]
        fn a_finished_step_outlasts_more_than_eight_incomplete_counts() {
            let (_dir, child) = exited_child();
            let churn = MAX_INCOMPLETE + 4;
            let counts = std::cell::Cell::new(0);
            let mut lost = false;
            let (out, _) = child
                .supervise_profile(
                    None,
                    |_| false,
                    |_, _| {
                        counts.set(counts.get() + 1);
                        if counts.get() > churn {
                            Sample::new()
                        } else {
                            gap(Gap::Unpinned)
                        }
                    },
                    || NO_LIMIT,
                    Some(&mut |_| lost = true),
                    || {
                        // Only the complete, empty count releases the reservation.
                        assert_eq!(counts.get(), churn + 1);
                        true
                    },
                )
                .unwrap();
            assert_eq!(out.status, 0);
            assert!(!out.limit_reached() && !out.stopped && !out.killed && !lost);
        }

        /// As the builder waits: a loss pauses admission, and supervision goes on.
        #[test]
        fn a_finished_step_lost_after_its_exit_keeps_its_reservation_until_proved_empty() {
            let (_dir, mut child) = exited_child();
            child.exit_limit = Duration::ZERO;
            let churn = 2 * MAX_INCOMPLETE + 2;
            let counts = std::cell::Cell::new(0);
            let mut paused_at = Vec::new();
            let mut retired = 0;
            let error = child
                .supervise_profile(
                    None,
                    |_| false,
                    |_, _| {
                        counts.set(counts.get() + 1);
                        if counts.get() > churn {
                            Sample::new()
                        } else {
                            gap(Gap::Unpinned)
                        }
                    },
                    || NO_LIMIT,
                    Some(&mut |_| paused_at.push(counts.get())),
                    || {
                        // Neither the loss nor the gaps after it release the reservation.
                        assert_eq!(counts.get(), churn + 1);
                        retired += 1;
                        true
                    },
                )
                .unwrap_err();
            assert!(error.get_ref().unwrap().is::<IncompleteCensus>());
            // The first loss pauses admission, and eight more gaps repeat the pause.
            assert_eq!(paused_at, [MAX_INCOMPLETE, 2 * MAX_INCOMPLETE]);
            assert_eq!(retired, 1);
        }

        /// As the `cap` command waits, which has no reservation: the loss is its result.
        #[test]
        fn the_cap_command_refuses_a_finished_step_that_is_never_proved_empty() {
            let (_dir, mut child) = exited_child();
            child.exit_limit = Duration::ZERO;
            let error = child
                .supervise_profile(
                    None,
                    |_| false,
                    |_, _| gap(Gap::Unpinned),
                    || NO_LIMIT,
                    None,
                    || panic!("retired without a complete, empty count"),
                )
                .unwrap_err();
            assert!(error.get_ref().unwrap().is::<IncompleteCensus>());
        }

        #[test]
        fn a_limit_first_seen_after_the_exit_does_not_replace_the_lost_census() {
            let (_dir, mut child) = exited_child();
            child.exit_limit = Duration::ZERO;
            let mut counts = 0;
            let error = child
                .supervise_profile(
                    None,
                    |_| false,
                    |_, _| {
                        counts += 1;
                        if counts > MAX_INCOMPLETE {
                            return Sample::new();
                        }
                        Sample {
                            // Only the last strict count sees the worker over the cap.
                            rss: if counts == MAX_INCOMPLETE { 2 << 30 } else { 1 },
                            ..gap(Gap::NewProcess)
                        }
                    },
                    || NO_LIMIT,
                    None,
                    || true,
                )
                .unwrap_err();
            assert!(error.get_ref().unwrap().is::<IncompleteCensus>());
            assert_eq!(counts, MAX_INCOMPLETE);
        }

        /// A tree that forks and exits at every count, over a real leader. `rss` is what
        /// each incomplete count still sees, and the leader's input closes after `counts`.
        fn churn(
            rss: u64,
            counts: usize,
            limit: impl Fn(usize) -> Option<Duration>,
        ) -> (io::Result<crate::CapOutcome>, usize, bool) {
            let (_dir, mut child) = child_with_missing_marker(&std::process::Command::new("cat"));
            let mut input = child.take_stdin();
            let leader = child.id();
            let seen = std::cell::Cell::new(0);
            let ended = std::cell::Cell::new(0);
            let mut lost = false;
            let result = child.supervise_profile(
                None,
                |_| false,
                |_, _| {
                    seen.set(seen.get() + 1);
                    if seen.get() == counts {
                        input.take();
                    }
                    if crate::exited_unreaped(leader).unwrap() {
                        // Four incomplete counts of the tree that is left, then a complete one.
                        ended.set(ended.get() + 1);
                        if ended.get() > 4 {
                            return Sample::new();
                        }
                    }
                    Sample {
                        rss,
                        ..gap(Gap::NewProcess)
                    }
                },
                || CensusFigures {
                    limit: limit(seen.get()),
                    ..NO_LIMIT
                },
                Some(&mut |_| lost = true),
                || {
                    // Only a complete, empty count releases the reservation.
                    assert_eq!(ended.get(), 5);
                    true
                },
            );
            (result.map(|(out, _)| out), seen.get(), lost)
        }

        #[test]
        fn a_tree_that_always_churns_passes_after_more_than_eight_incomplete_counts() {
            let counts = MAX_INCOMPLETE + 2;
            let (out, seen, lost) = churn(1, counts, |_| Some(Duration::from_secs(3600)));
            let out = out.unwrap();
            assert_eq!(out.status, 0);
            assert!(!out.limit_reached() && !out.stopped && !lost);
            assert!(seen > counts);
        }

        #[test]
        fn a_tree_that_always_churns_is_stopped_over_its_cap() {
            let (out, _, lost) = churn(2 << 30, usize::MAX, |_| None);
            let out = out.unwrap();
            assert!(out.memory_limit && !lost);
            assert_ne!(out.status, 0);
        }

        #[test]
        fn no_complete_count_for_the_limit_stops_the_step() {
            // The limit is read again at each count, so a change reaches a running step.
            let changed = MAX_INCOMPLETE + 2;
            let (out, seen, lost) = churn(1, usize::MAX, |seen| {
                (seen >= changed).then_some(Duration::ZERO)
            });
            let error = out.unwrap_err();
            assert!(error.get_ref().unwrap().is::<IncompleteCensus>());
            assert!(lost && seen > changed);
        }
    }

    fn bind_all(pid: u32) -> Bound<u32> {
        Bound::Pinned(pid)
    }

    #[test]
    fn churn_between_listings_is_pinned_before_the_census() {
        // Each listing adds a fork from another build until it goes quiet.
        let listings = [
            vec![1, 2, 9],
            vec![1, 2, 3, 9],
            vec![2, 3, 4],
            vec![2, 3, 4],
        ];
        let mut calls = 0;
        let (census, bound) = settle(
            9,
            || {
                calls += 1;
                Ok(listings[calls - 1].clone())
            },
            bind_all,
        )
        .unwrap();
        assert_eq!(calls, 4);
        assert_eq!(census, vec![2, 3, 4]);
        assert!(
            census
                .iter()
                .all(|pid| matches!(bound.get(pid), Some(Bound::Pinned(_))))
        );
        assert!(!bound.contains_key(&9));
    }

    #[test]
    fn persistent_churn_or_an_unpinnable_pid_stays_a_gap() {
        let mut next = 10;
        let (census, bound) = settle(
            0,
            || {
                next += 1;
                Ok(vec![1, next])
            },
            bind_all,
        )
        .unwrap();
        assert_eq!(next, 11 + MAX_INCOMPLETE as u32);
        assert!(!bound.contains_key(&census[1]));

        let mut binds = 0;
        let (census, bound) = settle(
            0,
            || Ok(vec![1, 2]),
            |pid| {
                binds += 1;
                if pid == 2 {
                    Bound::Unbound
                } else {
                    Bound::Pinned(pid)
                }
            },
        )
        .unwrap();
        assert_eq!(census, vec![1, 2]);
        assert!(matches!(bound.get(&2), Some(Bound::Unbound)));
        // The unpinnable PID is retried each round, the pinned one only once.
        assert_eq!(binds, 1 + MAX_INCOMPLETE);
    }

    #[test]
    fn probe_retries_incomplete_censuses_only_up_to_the_limit() {
        let mut attempts = 0;
        let sample = verification_sample(|| {
            attempts += 1;
            Ok(Sample {
                gap: (attempts != 2).then_some(Gap::Unpinned),
                ..Sample::new()
            })
        })
        .unwrap();
        assert!(sample.complete());
        assert_eq!(attempts, 2);

        let mut attempts = 0;
        assert!(
            verification_sample(|| {
                attempts += 1;
                Ok(Sample {
                    gap: Some(Gap::Unpinned),
                    ..Sample::new()
                })
            })
            .is_err()
        );
        assert_eq!(attempts, MAX_INCOMPLETE);
    }

    const NO_LIMIT: CensusFigures = CensusFigures {
        limit: None,
        retries: 8,
    };

    fn gap(gap: Gap) -> Sample {
        Sample {
            gap: Some(gap),
            ..Sample::new()
        }
    }

    #[test]
    fn a_running_step_outlasts_gaps_until_none_was_complete_for_the_limit() {
        let mut census = IncompleteCensus::default();
        let limit = Some(Duration::from_secs(60));
        let mut see = |sample: &Sample, at: u64, limit| {
            let at = Duration::from_secs(at);
            let figures = CensusFigures { limit, retries: 0 };
            let lost = census.observe(sample, false, true, false, at, figures);
            lost.unwrap()
        };
        let missing = gap(Gap::Unpinned);
        for at in 1..60 {
            assert!(see(&missing, at, limit).is_none());
        }
        // One complete count starts the time again.
        assert!(see(&Sample::new(), 60, limit).is_none());
        for at in 61..120 {
            assert!(see(&missing, at, limit).is_none());
        }
        // The limit in force at each count applies; none never stops the step.
        assert!(see(&missing, 100_000, None).is_none());
        let mut leader = Sample::new();
        leader.add_rss(None, Gap::LeaderRss);
        let error = see(&leader, 100_001, limit).unwrap();
        // Bounded, however long the gap was.
        assert_eq!(error.gaps.len(), MAX_INCOMPLETE);
        let text = error.to_string();
        assert!(text.starts_with("incomplete step process or RSS census for 60 s ("));
        assert!(text.contains("Unpinned") && text.contains("LeaderRss"));
    }

    /// r18 on #3198: the time ran from the first gap, so gaps just after a complete
    /// count and one past the limit left the step running.
    #[test]
    fn the_limit_runs_from_the_step_start_or_the_latest_complete_count() {
        let figures = CensusFigures {
            limit: Some(Duration::from_secs(1)),
            retries: 8,
        };
        let missing = gap(Gap::Unpinned);
        for start in [None, Some(0), Some(5000)] {
            let mut census = IncompleteCensus::default();
            let mut see = |sample: &Sample, ms| {
                let at = Duration::from_millis(ms);
                let lost = census.observe(sample, false, true, false, at, figures);
                lost.unwrap().is_some()
            };
            if let Some(ms) = start {
                assert!(!see(&Sample::new(), ms));
            }
            let start = start.unwrap_or(0);
            for ms in (500..=850).step_by(50) {
                assert!(!see(&missing, start + ms));
            }
            assert!(!see(&missing, start + 999));
            assert!(see(&missing, start + 1350));
        }
    }

    #[test]
    fn only_the_configured_number_of_incomplete_counts_is_repeated_at_once() {
        let mut census = IncompleteCensus::default();
        let missing = gap(Gap::Unpinned);
        let with = |retries| CensusFigures {
            limit: None,
            retries,
        };
        let mut see = |sample: &Sample, retries| {
            let figures = with(retries);
            let lost = census.observe(sample, false, true, false, Duration::ZERO, figures);
            assert!(lost.unwrap().is_none());
            census.repeat(figures)
        };
        assert!(!see(&Sample::new(), 2));
        assert_eq!([2; 3].map(|n| see(&missing, n)), [true, true, false]);
        // A changed figure applies to the gaps that are already counted.
        assert!(see(&missing, 4));
        assert!(!see(&missing, 0));
        assert!(!see(&Sample::new(), 2));
        assert!(see(&missing, 2));
    }

    #[test]
    fn a_stop_or_an_exit_without_a_limit_loses_the_census_after_eight_gaps_of_its_own() {
        let missing = gap(Gap::Unpinned);
        for leader_live in [true, false] {
            let mut census = IncompleteCensus::default();
            let mut see = |stopping| {
                census
                    .observe(
                        &missing,
                        false,
                        leader_live,
                        stopping,
                        Duration::ZERO,
                        NO_LIMIT,
                    )
                    .unwrap()
            };
            for _ in 0..100 {
                assert!(see(false).is_none());
            }
            // Neither the gaps before the stop nor the running step's limit count.
            for _ in 1..MAX_INCOMPLETE {
                assert!(see(true).is_none());
            }
            assert!(see(true).is_some());
        }
    }

    #[test]
    fn after_the_exit_the_gaps_must_also_last_for_the_limit() {
        let figures = CensusFigures {
            limit: Some(EXIT_LIMIT),
            retries: 0,
        };
        let missing = gap(Gap::Unpinned);
        let ms = Duration::from_millis;
        let exit = Duration::from_secs(5000);
        let mut census = IncompleteCensus::default();
        let mut see = |sample: &Sample, leader_live, at| {
            let lost = census.observe(sample, false, leader_live, true, at, figures);
            lost.unwrap()
        };
        // Gaps of a stop before the exit do not use up the time after it.
        for _ in 1..MAX_INCOMPLETE {
            assert!(see(&missing, true, exit - ms(50)).is_none());
        }
        for n in 0..100 {
            assert!(see(&missing, false, exit + ms(50 * n)).is_none());
        }
        // A complete count that still shows a tree starts the time again.
        let complete = exit + EXIT_LIMIT - ms(1);
        assert!(see(&Sample::new(), false, complete).is_none());
        for _ in 0..MAX_INCOMPLETE {
            assert!(see(&missing, false, complete + EXIT_LIMIT - ms(1)).is_none());
        }
        let lost = see(&missing, false, complete + EXIT_LIMIT).unwrap();
        // It is not the running step's limit.
        assert!(!lost.limited());
        // One slow count is not enough, however late it comes.
        assert!(see(&Sample::new(), false, exit * 2).is_none());
        for _ in 1..MAX_INCOMPLETE {
            assert!(see(&missing, false, exit * 3).is_none());
        }
        assert!(see(&missing, false, exit * 3).is_some());
    }

    #[test]
    fn an_orphan_first_seen_after_a_blind_sweep_gets_its_kill_grace() {
        let mut grace = KillGrace::default();
        grace.record(Duration::ZERO, false, 0);
        let seen = Duration::from_secs(30);
        assert!(!grace.started());
        grace.record(seen, false, 1);
        grace.record(Duration::from_secs(31), false, 0);
        grace.record(Duration::from_secs(32), false, 1);
        assert_eq!(grace.0, Some(seen));
    }

    #[test]
    fn a_known_survivor_outlasts_kill_even_during_a_census_gap() {
        let missing = gap(Gap::EnumerationOrFiles(io::ErrorKind::NotFound));
        let mut census = IncompleteCensus::default();
        let mut see = |leader_live| {
            census.observe(&missing, true, leader_live, true, Duration::ZERO, NO_LIMIT)
        };
        assert!(see(true).unwrap_err().to_string().contains("after KILL"));
        for _ in 1..MAX_INCOMPLETE {
            assert!(see(false).unwrap().is_none());
        }
        assert!(see(true).unwrap_err().to_string().contains("after KILL"));
        let lost = see(false).unwrap().unwrap();
        assert_eq!(lost.sweep_error(), Some(io::ErrorKind::NotFound));
    }

    #[test]
    fn missing_task_data_is_not_a_zero_byte_process() {
        for rss in [None, Some(0)] {
            let mut sample = Sample::new();
            sample.add_rss(Some(100), Gap::WorkerRss);
            sample.add_rss(rss, Gap::WorkerRss);
            assert!(!sample.complete());
            assert_eq!(sample.rss, 100);
        }
    }
}
