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
/// The processes that carry the recorded command's nonce in their environment: its,
/// wherever they are (the nonce is random and only its descendants have it). None on
/// macOS, which shows no other process's environment.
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

/// KILL to every [`nonce_carriers`] until none is left (bounded). How many were
/// signalled. At a takeover this reaches a command still starting: a `systemd-run`
/// whose scope does not exist yet carries the nonce and has run nothing (hgl-ai#778 r3
/// F3).
pub fn kill_carriers(nonce: &str) -> usize {
    let mut signalled = std::collections::BTreeSet::new();
    let end = Instant::now() + crate::SHELL_GRACE;
    loop {
        let left = nonce_carriers(nonce);
        if left.is_empty() || Instant::now() >= end {
            break;
        }
        for p in &left {
            signalled.insert(p.pid());
            let _ = p.signal(libc::SIGKILL);
        }
        std::thread::sleep(crate::POLL);
    }
    signalled.len()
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
    let end = Instant::now() + crate::SHELL_GRACE;
    loop {
        let left = session.members(ours);
        if left.is_empty() || Instant::now() >= end {
            break;
        }
        for p in &left {
            signalled.insert(p.pid());
            let _ = p.signal(libc::SIGKILL);
        }
        std::thread::sleep(crate::POLL);
    }
    signalled.len()
}
