//! The containers of recorded commands (docs/build.md §2b, BUILD-19): what holds a
//! command's descendants once it exits, and how its owner, or a successor, finds and
//! signals them.
//!
//! - A transient slice ([`Method::Scope`](crate::Method::Scope), Linux): the command's
//!   scope and every cap started inside it ([`SLICE_ENV`](crate::SLICE_ENV)) join it, and
//!   its cgroup lists every descendant. An empty cgroup proves that none is left. The
//!   slice's name holds the command's nonce, so no other command has it.
//! - A session ([`Method::Rlimit`](crate::Method::Rlimit), macOS): the command leads a
//!   session of its own. A descendant can leave it and clear its environment, so nothing
//!   proves a session empty. A process is signalled only when it is in the session and
//!   carries the command's nonce ([`NONCE_ENV`]): a session id reused by an unrelated
//!   process is left alone.
//!
//! Nothing here signals a process for a file it holds open or its working directory.

use std::path::PathBuf;
use std::time::{Duration, Instant};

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

/// The slice of the recorded command `nonce`: below the slice this process's caps join
/// ([`SLICE_ENV`](crate::SLICE_ENV), a turn's), else below `app.slice`. A dash in a slice
/// name is a level of the hierarchy.
pub fn record_slice(nonce: &str) -> String {
    let parent = std::env::var(crate::SLICE_ENV)
        .ok()
        .filter(|s| crate::valid_slice(s))
        .and_then(|s| s.strip_suffix(".slice").map(str::to_owned))
        .unwrap_or_else(|| "app".to_owned());
    format!("{parent}-hgl_ai_rec_{nonce}.slice")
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

/// The processes in slice `name` now: empty when its cgroup is gone. `None` when the
/// cgroup cannot be found from here, which proves nothing.
pub fn slice_members(name: &str) -> Option<Vec<u32>> {
    if !is_record_slice(name) {
        return None;
    }
    let dir = slice_cgroup(name)?;
    Some(if dir.is_dir() {
        crate::cgroup_procs(&dir)
    } else {
        Vec::new()
    })
}

/// Empty slice `name`: TERM to every member, KILL to what is left after `grace`. Whether
/// it is proven empty, and whether it held anything to signal.
pub fn empty_slice(name: &str, grace: Duration) -> (bool, bool) {
    if !is_record_slice(name) {
        return (false, false);
    }
    let Some(dir) = slice_cgroup(name) else {
        return (false, false);
    };
    let held = dir.is_dir() && !crate::cgroup_procs(&dir).is_empty();
    if held {
        crate::drain(&dir, grace);
    }
    (!dir.is_dir() || crate::cgroup_procs(&dir).is_empty(), held)
}

/// Stop slice `name` and drop its runtime settings.
pub fn stop_slice(name: &str) {
    if is_record_slice(name) {
        crate::remove_slice(name);
    }
}

/// The processes positively of the recorded command `nonce` whose session is `sid`: in
/// that session and carrying its nonce. Each handle reaches that process only.
pub fn session_members(sid: u32, nonce: &str) -> Vec<Process> {
    if sid <= 1 || !valid_nonce(nonce) {
        return Vec::new();
    }
    let me = std::process::id();
    procs::list()
        .into_iter()
        .filter(|p| p.pid != me && !p.zombie)
        .filter_map(|p| Process::open(p.pid).ok())
        .filter(|h| {
            h.session().is_ok_and(|s| s == sid) && h.carries(NONCE_ENV, nonce).unwrap_or(false)
        })
        .collect()
}

/// TERM to [`session_members`], KILL to those still there after `grace`. How many
/// processes were signalled. It proves nothing about a process that left the session.
pub fn empty_session(sid: u32, nonce: &str, grace: Duration) -> usize {
    let first = session_members(sid, nonce);
    if first.is_empty() {
        return 0;
    }
    let mut signalled: std::collections::BTreeSet<u32> = first.iter().map(Process::pid).collect();
    for p in &first {
        let _ = p.signal(libc::SIGTERM);
    }
    let end = Instant::now() + grace;
    while Instant::now() < end && !session_members(sid, nonce).is_empty() {
        std::thread::sleep(crate::POLL);
    }
    let end = Instant::now() + crate::SHELL_GRACE;
    loop {
        let left = session_members(sid, nonce);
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
            assert_eq!(slice_members(other), None);
            assert_eq!(empty_slice(other, Duration::ZERO), (false, false));
        }
    }

    #[test]
    fn an_invalid_session_or_nonce_reaches_no_process() {
        let nonce = "0123456789abcdef0123456789abcdef";
        // SAFETY: getsid(0) has no preconditions.
        let own = u32::try_from(unsafe { libc::getsid(0) }).unwrap();
        assert!(session_members(0, nonce).is_empty());
        assert!(session_members(1, nonce).is_empty());
        assert!(session_members(own, "not a nonce").is_empty());
        // This process's session holds no process with a fresh nonce.
        assert!(session_members(own, nonce).is_empty());
    }
}
