//! The containers of recorded commands (docs/build.md §2b, BUILD-19): what holds a
//! command's descendants once it exits, and how its owner, or a successor, finds and
//! signals them.
//!
//! - A transient scope or slice ([`Method::Scope`](crate::Method::Scope), Linux), whose
//!   cgroup lists every descendant: an empty cgroup proves that none is left. Its name
//!   holds the command's nonce, so no other command has it. A step gets a slice of its
//!   own ([`record_slice`]), which every cap started inside it joins
//!   ([`SLICE_ENV`](crate::SLICE_ENV)); other commands, which start no caps, a scope
//!   ([`record_scope`]), which costs one `systemd-run` and nothing more.
//! - A session ([`Method::Rlimit`](crate::Method::Rlimit), macOS): the command leads a
//!   session of its own. A descendant can leave it and clear its environment, so nothing
//!   proves a session empty. A process is signalled only when it is in the session and
//!   carries the command's nonce ([`NONCE_ENV`]): a session id reused by an unrelated
//!   process is left alone.
//!
//! Nothing here signals a process for a file it holds open or its working directory.

use std::io;
use std::path::PathBuf;
use std::time::Duration;

use crate::draining::{self, Polling};
use crate::procs::{self, Process};

/// The variable naming a recorded command's nonce in its environment and its
/// descendants'.
pub const NONCE_ENV: &str = "HGL_AI_RECORD";

/// A nonce's form: 32 lower-case hexadecimal digits.
pub fn valid_nonce(nonce: &str) -> bool {
    nonce.len() == 32
        && nonce
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The slice this process's caps join: [`SLICE_ENV`](crate::SLICE_ENV) (a turn's), else
/// `app.slice`, where `systemd-run --user` puts them by default.
pub(crate) fn parent_slice() -> String {
    std::env::var(crate::SLICE_ENV)
        .ok()
        .filter(|s| crate::valid_slice(s))
        .unwrap_or_else(|| "app.slice".to_owned())
}

/// The slice of the recorded command `nonce`, below [`parent_slice`]. A dash in a slice
/// name is a level of the hierarchy.
pub fn record_slice(nonce: &str) -> String {
    let parent = parent_slice();
    let stem = parent.strip_suffix(".slice").unwrap_or("app");
    format!("{stem}-hgl_ai_rec_{nonce}.slice")
}

/// The scope unit of the recorded command `nonce`, and the slice it is in.
pub fn record_scope(nonce: &str) -> (String, String) {
    (format!("hgl_ai_rec_{nonce}.scope"), parent_slice())
}

/// Whether `unit` is a scope [`record_scope`] names.
pub fn is_record_scope(unit: &str) -> bool {
    unit.strip_prefix("hgl_ai_rec_")
        .and_then(|u| u.strip_suffix(".scope"))
        .is_some_and(valid_nonce)
}

/// Whether `name` is a slice [`record_slice`] makes.
pub fn is_record_slice(name: &str) -> bool {
    crate::valid_slice(name)
        && name
            .strip_suffix(".slice")
            .and_then(|s| s.rsplit_once("-hgl_ai_rec_"))
            .is_some_and(|(_, nonce)| valid_nonce(nonce))
}

/// The cgroup directory of slice `name` below the user manager this process runs under
/// (`.../user@UID.service`), where `systemd-run --user` puts it: one directory for each
/// level of its name. `None` when this process is not under a user manager.
fn slice_cgroup(name: &str) -> Option<PathBuf> {
    let own = crate::read_limited("/proc/self/cgroup", crate::SMALL_READ).ok()?;
    let own = own.lines().find_map(|l| l.strip_prefix("0::"))?;
    let at = own.find("/user@")?;
    let end = own[at + 1..].find('/').map_or(own.len(), |i| at + 1 + i);
    let manager = &own[..end];
    if !manager.ends_with(".service") {
        return None;
    }
    let stem = name.strip_suffix(".slice")?;
    let mut dir = PathBuf::from(format!("/sys/fs/cgroup{manager}"));
    let mut level = String::new();
    for part in stem.split('-') {
        if !level.is_empty() {
            level.push('-');
        }
        level.push_str(part);
        dir.push(format!("{level}.slice"));
    }
    Some(dir)
}

/// The cgroup of a recorded command's container: the slice `slice` (a step's), or the
/// scope `unit` in it. `None` for a name no record gives, or where the cgroup cannot be
/// found from here.
fn container_cgroup(slice: &str, unit: Option<&str>) -> Option<PathBuf> {
    match unit {
        None if is_record_slice(slice) => slice_cgroup(slice),
        Some(u) if is_record_scope(u) && crate::valid_slice(slice) => {
            Some(slice_cgroup(slice)?.join(u))
        }
        _ => None,
    }
}

/// The processes in a recorded command's container now (see [`container_cgroup`]):
/// empty when its cgroup is gone. `None` when it cannot be found, which proves nothing.
pub fn members(slice: &str, unit: Option<&str>) -> Option<Vec<u32>> {
    let dir = container_cgroup(slice, unit)?;
    Some(if dir.is_dir() {
        crate::cgroup_procs(&dir)
    } else {
        Vec::new()
    })
}

/// Empty a recorded command's container (see [`container_cgroup`]): TERM to every
/// member, KILL to what is left after `grace`. Whether it is proven empty, and whether it
/// held anything to signal.
pub fn empty(slice: &str, unit: Option<&str>, grace: Duration) -> (bool, bool) {
    let Some(dir) = container_cgroup(slice, unit) else {
        return (false, false);
    };
    let held = dir.is_dir() && !crate::cgroup_procs(&dir).is_empty();
    if held {
        crate::drain(&dir, grace);
    }
    (!dir.is_dir() || crate::cgroup_procs(&dir).is_empty(), held)
}

/// Whether this service can account for every descendant in a recorded step slice.
pub fn step_slices_supported() -> bool {
    crate::Method::detect() == crate::Method::Scope && slice_cgroup("app.slice").is_some()
}

/// Anonymous resident bytes of this step and its nested scopes. The kernel
/// accounts shared pages once and excludes reclaimable file cache.
pub fn step_rss(name: &str) -> Option<u64> {
    let dir = container_cgroup(name, None)?;
    std::fs::read_to_string(dir.join("memory.stat"))
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("anon ")?.parse().ok())
}

/// A memory limit covers the entire slice, including nested scopes. Its
/// limit stays installed until the kernel reports that the subtree is empty.
pub struct StepSlice {
    name: String,
    dir: PathBuf,
}

impl StepSlice {
    pub fn limit(name: &str, spec: &crate::CapSpec) -> std::io::Result<Self> {
        let dir = container_cgroup(name, None)
            .ok_or_else(|| std::io::Error::other("cannot locate recorded step slice"))?;
        if !crate::make_slice(name, spec) {
            return Err(std::io::Error::other(format!(
                "cannot set {name} memory limit"
            )));
        }
        Ok(Self {
            name: name.into(),
            dir,
        })
    }

    pub fn reap(self, grace: Duration) {
        empty(&self.name, None, grace);
        stop_slice(&self.name);
        loop {
            // 'populated' includes nested scopes. A removed cgroup is empty.
            match std::fs::read_to_string(self.dir.join("cgroup.events")) {
                Ok(s) if s.lines().any(|l| l == "populated 0") => break,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                _ => {
                    // A member survived the bounded drain, or its membership
                    // could not yet be read. Keep the permit and its run record.
                    std::thread::sleep(grace);
                    empty(&self.name, None, grace);
                }
            }
        }
        clear_step_limit(&self.name);
    }

    /// Read the enclosing slice before reap. The inner scope's reporter
    /// can itself be killed, or finish before the kernel counts the kill.
    pub(crate) fn memory(&self) -> (String, Option<u64>) {
        let mut events = crate::read_limited(self.dir.join("memory.events"), crate::SMALL_READ)
            .unwrap_or_default();
        if let Ok(local) =
            crate::read_limited(self.dir.join("memory.events.local"), crate::SMALL_READ)
        {
            for line in local.lines() {
                events.push_str("\nlocal ");
                events.push_str(line);
            }
        }
        let peak = crate::read_limited(self.dir.join("memory.peak"), crate::SMALL_READ)
            .ok()
            .and_then(|s| s.trim().parse().ok());
        (events, peak)
    }
}

/// Remove the transient limit of a finished or recovered step.
pub fn clear_step_limit(name: &str) {
    if is_record_slice(name) {
        crate::systemctl(&["revert", name]);
    }
}

/// Stop a recorded step's slice. Any runtime limit is cleared separately once
/// it is empty. `--no-block` leaves the caller responsible for its members.
pub fn stop_slice(name: &str) {
    if is_record_slice(name) {
        crate::systemctl(&["stop", "--no-block", name]);
    }
}

/// The processes that carry the recorded command's nonce in their environment: its,
/// wherever they are (the nonce is random and only its descendants have it). None on
/// macOS, which shows no other process's environment. An error proves nothing.
pub fn nonce_carriers(nonce: &str) -> io::Result<Vec<Process>> {
    if !valid_nonce(nonce) {
        return Ok(Vec::new());
    }
    let me = std::process::id();
    Ok(procs::list()?
        .into_iter()
        .filter(|p| p.pid != me && !p.zombie)
        .filter_map(|p| Process::open(p.pid).ok())
        .filter(|h| h.carries(NONCE_ENV, nonce).unwrap_or(false))
        .collect())
}

/// KILL to every [`nonce_carriers`] until none is left (bounded). How many were
/// signalled; an error when the process list still failed at the end, or a process
/// outlasted KILL. At a takeover this reaches a command still starting: a `systemd-run` whose scope does not exist yet
/// carries the nonce and has run nothing (hgl-ai#778 r3 F3).
pub fn kill_carriers(nonce: &str) -> io::Result<usize> {
    let mut signalled = std::collections::BTreeSet::new();
    draining::kill(
        || nonce_carriers(nonce),
        |p: &Process, sig| {
            signalled.insert(p.pid());
            let _ = p.signal(sig);
        },
        &Polling::start(),
    )?;
    Ok(signalled.len())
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

    /// Whether the session is still the command's: the recorded leader lives, or one of
    /// `members` (pid and start token) is still in it.
    fn held(&self, members: &[(u32, u64)]) -> bool {
        self.leader_lives()
            || members.iter().any(|(pid, token)| {
                Process::open(*pid).is_ok_and(|p| {
                    p.start_token().is_ok_and(|t| t == *token)
                        && p.session().is_ok_and(|s| s == self.sid)
                })
            })
    }

    /// The processes positively the command's: in its session, and either the recorded
    /// leader lived when the session was first looked at (`ours`) or the process carries
    /// the nonce (where the environment can be read: not on macOS). Each handle reaches
    /// that process only.
    fn members(&self, ours: bool) -> io::Result<Vec<Process>> {
        if self.sid <= 1 || !valid_nonce(self.nonce) {
            return Ok(Vec::new());
        }
        let me = std::process::id();
        Ok(procs::list()?
            .into_iter()
            .filter(|p| p.pid != me && !p.zombie)
            .filter_map(|p| Process::open(p.pid).ok())
            .filter(|h| {
                h.session().is_ok_and(|s| s == self.sid)
                    && (ours || h.carries(NONCE_ENV, self.nonce).unwrap_or(false))
            })
            .collect())
    }
}

/// The processes positively of the recorded command (see [`Session`]) now. An error
/// proves nothing.
pub fn session_members(session: &Session) -> io::Result<Vec<Process>> {
    session.members(session.leader_lives())
}

/// TERM to [`session_members`], KILL to those still there after `grace`. How many
/// processes were signalled; an error when the process list still failed at the end, or a
/// process outlasted KILL. It proves nothing about a process that left the session.
pub fn empty_session(session: &Session, grace: Duration) -> io::Result<usize> {
    // The leader's TERM does not make its session another's. After a failed list, which
    // can hide that everything in it went, that is checked again.
    let members = draining::while_held(
        session.leader_lives(),
        |ours| session.members(ours),
        |p: &Process| Some((p.pid(), p.start_token().ok()?)),
        |last| session.held(last),
    );
    let mut signalled = std::collections::BTreeSet::new();
    draining::term_then_kill(
        members,
        |p: &Process, sig| {
            signalled.insert(p.pid());
            let _ = p.signal(sig);
        },
        grace,
        &Polling::start(),
    )?;
    Ok(signalled.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_slices_carry_their_nonce_and_nest_below_the_joined_slice() {
        let nonce = "0123456789abcdef0123456789abcdef";
        assert!(valid_nonce(nonce));
        for bad in ["", "0123", &nonce.to_uppercase(), &format!("{nonce}0")] {
            assert!(!valid_nonce(bad), "{bad}");
        }
        let slice = record_slice(nonce);
        assert!(
            slice.ends_with(&format!("-hgl_ai_rec_{nonce}.slice")),
            "{slice}"
        );
        assert!(is_record_slice(&slice));
        let (unit, parent) = record_scope(nonce);
        assert_eq!(unit, format!("hgl_ai_rec_{nonce}.scope"));
        assert!(is_record_scope(&unit) && crate::valid_slice(&parent));
        assert!(!is_record_scope("hgl_ai_rec_0123.scope") && !is_record_scope(&slice));
        assert!(is_record_slice(&format!(
            "app-hgl_ai_turn_x-hgl_ai_rec_{nonce}.slice"
        )));
        for other in [
            "app.slice",
            "app-hgl_ai_turn_x.slice",
            "app-hgl_ai_rec_0123.slice",
            &format!("app-hgl_ai_rec_{nonce}.scope"),
        ] {
            assert!(!is_record_slice(other), "{other}");
        }
    }

    /// The host's cgroups and sessions: the release build's integration step.
    #[cfg(feature = "integration")]
    mod integration {
        use super::*;

        #[test]
        fn only_a_record_container_is_looked_up() {
            let nonce = "0123456789abcdef0123456789abcdef";
            let (_, parent) = record_scope(nonce);
            assert_eq!(members(&parent, Some("run-1.scope")), None);
            assert_eq!(
                empty(&parent, Some("run-1.scope"), Duration::ZERO),
                (false, false)
            );
            for other in [
                "app.slice",
                "app-hgl_ai_turn_x.slice",
                "app-hgl_ai_rec_0123.slice",
                &format!("app-hgl_ai_rec_{nonce}.scope"),
            ] {
                assert_eq!(members(other, None), None);
                assert_eq!(empty(other, None, Duration::ZERO), (false, false));
            }
        }

        #[test]
        fn an_invalid_session_or_nonce_reaches_no_process() {
            let nonce = "0123456789abcdef0123456789abcdef";
            // SAFETY: getsid(0) has no preconditions.
            let own = u32::try_from(unsafe { libc::getsid(0) }).unwrap();
            let session = |sid, nonce, leader| Session { sid, leader, nonce };
            let none = |s: &Session| session_members(s).unwrap().is_empty();
            assert!(none(&session(0, nonce, None)));
            assert!(none(&session(1, nonce, None)));
            assert!(none(&session(own, "not a nonce", None)));
            // This process's session holds no process with a fresh nonce, and a leader whose
            // start token is not the recorded one is not the command's.
            assert!(none(&session(own, nonce, None)));
            assert!(none(&session(own, nonce, Some(u64::MAX))));
        }
    }
}
