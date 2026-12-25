pub const NONCE_ENV: &str = "HGL_AI_RECORD";

/// A nonce's form: 32 lower-case hexadecimal digits.
pub fn valid_nonce(nonce: &str) -> bool {
    nonce.len() == 32
        && nonce
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
use crate::procs::{self, Process};
use std::time::{Duration, Instant};
use std::{io, path::Path};
/// Names the slice that a cap, and each cap that its command starts, puts its scope in.
pub const SLICE_ENV: &str = "HGL_AI_SLICE";

/// Whether cap takes this name for its slice. It ignores any other, and uses its default.
pub(crate) fn valid_slice(name: &str) -> bool {
    name.len() <= 255
        && name.len() > ".slice".len()
        && name.ends_with(".slice")
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':'))
}

/// Where the kernel shows its cgroups (version 2).
pub(crate) const CGROUPS: &str = "/sys/fs/cgroup";

/// The cgroups below `root` whose name `pick` takes. A name of ours is there once at most.
/// Not one directory is left out: an error says that the look was not complete.
pub(crate) fn cgroups(
    root: &Path,
    pick: impl Fn(&str) -> bool,
) -> io::Result<Vec<std::path::PathBuf>> {
    // Another hierarchy shows no processes of ours, which would prove nothing.
    root.join("cgroup.controllers").metadata()?;
    let mut found = Vec::new();
    let mut open = vec![root.to_owned()];
    while let Some(dir) = open.pop() {
        let entries = match std::fs::read_dir(&dir) {
            // Only an empty cgroup can be removed.
            Err(e) if e.kind() == io::ErrorKind::NotFound && dir != root => continue,
            entries => entries?,
        };
        for entry in entries {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            match entry.file_name().to_str() {
                Some(name) if pick(name) => found.push(entry.path()),
                _ => open.push(entry.path()),
            }
        }
    }
    Ok(found)
}

/// Whether the kernel says that no process is in this cgroup nor below it.
fn unpopulated(cgroup: &Path) -> io::Result<bool> {
    match std::fs::read_to_string(cgroup.join("cgroup.events")) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(!cgroup.try_exists()?),
        events => Ok(events?.lines().any(|line| line == "populated 0")),
    }
}

/// Whether no process is left in `slice`. A slice that is not there has none.
pub(crate) fn slice_is_empty(root: &Path, slice: &str) -> io::Result<bool> {
    for cgroup in cgroups(root, |name| name == slice)? {
        if !unpopulated(&cgroup)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The slices named `prefix...` that have no process.
pub(crate) fn empty_slices(root: &Path, prefix: &str) -> io::Result<Vec<String>> {
    let mut found = cgroups(root, |name| {
        name.starts_with(prefix) && name.ends_with(".slice")
    })?;
    found.retain(|cgroup| unpopulated(cgroup).unwrap_or(false));
    let name = |cgroup: &std::path::PathBuf| Some(cgroup.file_name()?.to_str()?.to_owned());
    Ok(found.iter().filter_map(name).collect())
}

/// The processes that carry the recorded command's nonce in their environment: its,
/// wherever they are (the nonce is random and only its descendants have it). None on
/// macOS, which shows no other process's environment. That none is found proves nothing:
/// a descendant can start with another environment, and one may not be readable.
pub fn nonce_carriers(nonce: &str) -> Vec<Process> {
    if !valid_nonce(nonce) {
        return Vec::new();
    }
    let me = std::process::id();
    procs::list()
        .into_iter()
        .filter(|p| p.pid != me && !p.zombie)
        .filter_map(|p| Process::open(p.pid).ok())
        .filter(|h| h.carries(NONCE_ENV, nonce).unwrap_or(false))
        .collect()
}

/// Which of `nonces` this process carries. `None` too where that cannot be read.
pub(crate) fn carried(pid: u32, nonces: &[&str]) -> Option<usize> {
    let process = Process::open(pid).ok()?;
    process.carried(NONCE_ENV, nonces).ok()?
}

/// KILL to every [`nonce_carriers`] until none is left (bounded). How many were
/// signalled. At a takeover this reaches a command still starting: a `systemd-run`
/// whose scope does not exist yet carries the nonce and has run nothing (hgl-ai#778 r3
/// F3).
pub fn kill_carriers(nonce: &str) -> usize {
    let mut signalled = std::collections::BTreeSet::new();
    kill_found(&mut signalled, crate::SHELL_GRACE, || nonce_carriers(nonce));
    signalled.len()
}

/// KILL to all that `find` finds, until it finds none or `grace` is over. What the first
/// look finds gets its KILL in any case: on a busy host one look can take longer.
fn kill_found(
    signalled: &mut std::collections::BTreeSet<u32>,
    grace: Duration,
    find: impl Fn() -> Vec<Process>,
) {
    let end = Instant::now() + grace;
    loop {
        let left = find();
        if left.is_empty() {
            break;
        }
        for p in &left {
            signalled.insert(p.pid());
            let _ = p.signal(libc::SIGKILL);
        }
        if Instant::now() >= end {
            break;
        }
        std::thread::sleep(crate::POLL);
    }
}

/// The session a recorded command leads: its id (the leader's pid), the leader's
/// [`Process::start_token`] where it was read, and the command's nonce.
#[derive(Debug, Clone, Copy)]
pub struct Session<'a> {
    pub sid: u32,
    pub leader: Option<u64>,
    pub nonce: &'a str,
}

impl Session<'_> {
    /// Whether the recorded leader lives: the process with pid `sid` and its start
    /// token. A session id is not reused while its leader lives, nor while any process
    /// is in the session, so every process in it is then the command's.
    fn leader_lives(&self) -> bool {
        self.leader.is_some_and(|token| {
            Process::open(self.sid)
                .and_then(|p| p.start_token())
                .is_ok_and(|t| t == token)
        })
    }

    /// The processes positively the command's: in its session, and either the recorded
    /// leader lived when the session was first looked at (`ours`) or the process carries
    /// the nonce (where the environment can be read: not on macOS). Each handle reaches
    /// that process only.
    fn members(&self, ours: bool) -> Vec<Process> {
        if self.sid <= 1 || !valid_nonce(self.nonce) {
            return Vec::new();
        }
        let me = std::process::id();
        procs::list()
            .into_iter()
            .filter(|p| p.pid != me && !p.zombie)
            .filter_map(|p| Process::open(p.pid).ok())
            .filter(|h| {
                h.session().is_ok_and(|s| s == self.sid)
                    && (ours || h.carries(NONCE_ENV, self.nonce).unwrap_or(false))
            })
            .collect()
    }
}

/// The processes positively of the recorded command (see [`Session`]) now.
pub fn session_members(session: &Session) -> Vec<Process> {
    session.members(session.leader_lives())
}

/// TERM to the session's recorded leader. Whether it ran and got it.
pub(crate) fn stop_leader(session: &Session) -> bool {
    // The token is read through the handle that gets the signal, so another process that
    // took the pid meanwhile does not.
    leads(session)
        && Process::open(session.sid).is_ok_and(|p| {
            p.start_token().is_ok_and(|t| session.leader == Some(t))
                && p.signal(libc::SIGTERM).is_ok()
        })
}

/// Wait until the recorded leader exits, or until `end`.
pub(crate) fn await_leader(session: &Session, end: Instant) {
    while leads(session) && Instant::now() < end {
        std::thread::sleep(crate::POLL);
    }
}

/// Whether the process `sid` that had the start token `leader` has certainly exited.
pub(crate) fn leader_gone(sid: u32, leader: u64) -> bool {
    let token = Process::open(sid).and_then(|p| p.start_token());
    shows_exit(sid, leader, token.ok())
}

/// `token` is what the process at `sid` has now. That it could not be read (`None`) shows
/// nothing: then the pid must be free, or a zombie's.
fn shows_exit(sid: u32, leader: u64, token: Option<u64>) -> bool {
    token.is_some_and(|token| token != leader)
        || procs::get(sid).is_some_and(|p| p.zombie)
        || procs::is_absent(sid)
}

/// A zombie has exited: nobody has reaped it yet.
fn leads(session: &Session) -> bool {
    session.sid > 1 && session.leader_lives() && procs::get(session.sid).is_some_and(|p| !p.zombie)
}

/// TERM to [`session_members`], KILL to those still there after `grace`. How many
/// processes were signalled. It proves nothing about a process that left the session.
pub fn empty_session(session: &Session, grace: Duration) -> usize {
    // Decided once: the leader's TERM does not make its session another's.
    drain_session(session, grace, session.leader_lives())
}

/// A setsid child still owned by the launcher pins its session until reaped.
/// On macOS its start token can already be unavailable after exit.
pub(crate) fn empty_child_session(
    session: &Session,
    child: &std::process::Child,
    grace: Duration,
) -> usize {
    assert_eq!(session.sid, child.id());
    drain_session(session, grace, true)
}

fn drain_session(session: &Session, grace: Duration, ours: bool) -> usize {
    let first = session.members(ours);
    if first.is_empty() {
        return 0;
    }
    let mut signalled: std::collections::BTreeSet<u32> = first.iter().map(Process::pid).collect();
    for p in &first {
        let _ = p.signal(libc::SIGTERM);
    }
    let end = Instant::now() + grace;
    while Instant::now() < end && !session.members(ours).is_empty() {
        std::thread::sleep(crate::POLL);
    }
    kill_found(&mut signalled, crate::SHELL_GRACE, || session.members(ours));
    signalled.len()
}

// A real process gets the signal.
#[cfg(all(test, feature = "integration"))]
mod tests {
    use super::*;

    /// hgl-ai#3219: on macOS every failed read of the token looks like an exit.
    #[test]
    fn a_process_that_cannot_be_looked_at_has_not_exited() {
        let me = std::process::id();
        let token = Process::open(me).unwrap().start_token().unwrap();
        assert!(!shows_exit(me, token, None));
        assert!(!leader_gone(me, token));
        // Another process has the pid now.
        assert!(leader_gone(me, token.wrapping_add(1)));
    }

    #[cfg(feature = "integration")]
    #[test]
    fn a_process_that_has_exited_is_gone_before_and_after_it_is_reaped() {
        let mut child = std::process::Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let sid = child.id();
        let token = crate::exec::launch::leader_token(sid).unwrap();
        assert!(!leader_gone(sid, token) && !shows_exit(sid, token, None));
        drop(child.stdin.take());
        // Its exit, without reaping it.
        // SAFETY: the child is this process's own, and `info` is a valid place to write.
        let exited = unsafe {
            let mut info = std::mem::zeroed::<libc::siginfo_t>();
            libc::waitid(
                libc::P_PID,
                sid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        assert_eq!(exited, 0);
        assert!(shows_exit(sid, token, None));
        child.wait().unwrap();
        assert!(leader_gone(sid, token));
    }

    /// hgl-ai#3007: on a busy host one look at the processes can outlast the grace.
    #[test]
    fn a_look_longer_than_the_grace_still_kills_what_it_found() {
        use std::os::unix::process::ExitStatusExt as _;
        let mut child = std::process::Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let mut signalled = Default::default();
        kill_found(&mut signalled, Duration::ZERO, || {
            vec![Process::open(child.id()).unwrap()]
        });
        assert!(signalled.contains(&child.id()));
        // Without the kill it ends by itself here, as its input closes.
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGKILL));
    }
}
