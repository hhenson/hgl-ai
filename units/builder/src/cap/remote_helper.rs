//! The remote helper of a POSIX proxy remote (docs/build.md §2a, BUILD-19, hgl-ai#1445).
//!
//! A remote `sh` has no session tool on macOS and no process table a shell can read
//! there, so the proxy stages its own binary under `work_dir/bin` and runs it as
//! `<helper> __remote-helper <op> ...` ([`ARG`]). The hgl-ai binary dispatches [`ARG`]
//! to [`main`] before it parses its command line; nothing here needs a runtime, a
//! configuration or the hub. Processes are read through [`crate::procs`]: `/proc`
//! on Linux, libproc on macOS.
//!
//! - `session NONCE PROG ARGS...`: run PROG as the leader of a new session (`sid == pid`),
//!   with `HGL_AI_RECORD=<NONCE>` from its start. A process group leader cannot start a
//!   session, so it starts PROG in a child that does, waits, and exits with the child's
//!   status (`128 + signal` for a signal).
//! - `token PID`: print the start token of PID, the `leader` of a session record:
//!   `p:<starttime>` (Linux) or `u:<unique id>` (macOS). Exit 1 when it cannot be read.
//! - `drain SID GRACE NONCE`: from inside the live session SID, TERM every other member and
//!   every process that carries NONCE (Linux) in any session, KILL what is left after GRACE
//!   seconds. Exit 1 if some still run.
//! - `kill SID LEADER NONCE GRACE`: the takeover's kill of a recorded session; prints
//!   `killed=<n> left=<n>`, `left` the command's processes that still run. A process is
//!   signalled only on proof: the recorded leader lives with its token, or the process
//!   carries `HGL_AI_RECORD=<NONCE>` (Linux), in any session. A live leader is stopped
//!   first and killed last.
//! - `kill-record PATH GRACE`: `kill` for the session of the record at PATH, or
//!   `kill-nonce` for the nonce in its name when the record does not name a session.
//! - `kill-nonce NONCE`: KILL every process that carries NONCE; prints as `kill` does.
//! - `sync PATH`: flush the file to its disk.
//! - `probe`: print [`probe_line`], which the proxy checks after staging.

use std::ffi::{OsStr, OsString};
use std::io::Read as _;
use std::time::{Duration, Instant};

use crate::container::{NONCE_ENV, kill_carriers, nonce_carriers, valid_nonce};
use crate::procs::{self, Process};

/// The first argument that selects the remote helper in the hgl-ai binary.
pub const ARG: &str = "__remote-helper";
/// The helper's protocol: raised when an operation changes its arguments or output.
pub const PROTOCOL: u32 = 5;
/// How often a drain looks at the session again.
const POLL: Duration = Duration::from_millis(50);
/// How long KILL is given to take effect.
const KILL_WAIT: Duration = Duration::from_secs(2);
/// Bound on a record read by `kill-record`.
const RECORD_READ: u64 = 64 << 10;

/// What `probe` prints for a helper built for `os` and `arch`.
pub fn probe_line(os: &str, arch: &str) -> String {
    format!("hgl-ai-remote-helper protocol={PROTOCOL} os={os} arch={arch}")
}

/// Run the helper operation in `args` (after [`ARG`]); the process's exit status.
pub fn main(args: impl IntoIterator<Item = OsString>) -> i32 {
    let mut args = args.into_iter();
    let op = args.next();
    let rest: Vec<OsString> = args.collect();
    let text = |i: usize| rest.get(i).and_then(|a| a.to_str()).unwrap_or("");
    match op.as_deref().and_then(OsStr::to_str) {
        Some("session") if rest.len() > 1 && valid_nonce(text(0)) => {
            session(text(0), &rest[1], &rest[2..])
        }
        Some("token") => match text(0).parse().ok().and_then(token) {
            Some(t) => {
                println!("{t}");
                0
            }
            None => 1,
        },
        Some("drain") if valid_nonce(text(2)) => match (text(0).parse(), seconds(text(1))) {
            (Ok(sid), Some(grace)) => i32::from(!drain(sid, grace, text(2))),
            _ => usage(),
        },
        Some("kill") if valid_nonce(text(2)) => match (text(0).parse(), seconds(text(3))) {
            (Ok(sid), Some(grace)) => {
                println!("{}", kill(sid, text(1), text(2), grace));
                0
            }
            _ => usage(),
        },
        Some("kill-record") => match seconds(text(1)) {
            Some(grace) => match record_nonce(text(0)) {
                Some(nonce) => {
                    let (sid, leader) = read_record(text(0), nonce).unwrap_or_default();
                    println!("{}", kill(sid, &leader, nonce, grace));
                    0
                }
                None => {
                    eprintln!("hgl-ai: unreadable remote record");
                    1
                }
            },
            None => usage(),
        },
        Some("kill-nonce") if valid_nonce(text(0)) => {
            println!("{}", kill_nonce(text(0)));
            0
        }
        Some("sync") if !text(0).is_empty() => {
            match std::fs::File::open(text(0)).and_then(|f| f.sync_all()) {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("hgl-ai: writing a remote record: {e}");
                    1
                }
            }
        }
        Some("probe") => {
            println!(
                "{}",
                probe_line(std::env::consts::OS, std::env::consts::ARCH)
            );
            0
        }
        _ => usage(),
    }
}

fn usage() -> i32 {
    eprintln!("hgl-ai: unknown remote helper operation");
    2
}

fn seconds(s: &str) -> Option<Duration> {
    s.parse::<u64>().ok().map(Duration::from_secs)
}

/// `session NONCE PROG ARGS...`.
fn session(nonce: &str, prog: &OsStr, args: &[OsString]) -> i32 {
    use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
    let mut cmd = std::process::Command::new(prog);
    cmd.args(args).env(NONCE_ENV, nonce);
    // SAFETY: setsid has no memory-safety preconditions; this process is single-threaded.
    if unsafe { libc::setsid() } >= 0 {
        let e = cmd.exec();
        eprintln!("hgl-ai: starting a remote session: {e}");
        return 127;
    }
    // A process group leader: the session is the child's.
    // SAFETY: setsid is async-signal-safe and runs only in the child.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    match cmd.status() {
        Ok(s) => s.code().unwrap_or_else(|| 128 + s.signal().unwrap_or(0)),
        Err(e) => {
            eprintln!("hgl-ai: starting a remote session: {e}");
            127
        }
    }
}

/// The start token of `pid` as a session record holds it.
fn token(pid: u32) -> Option<String> {
    let t = Process::open(pid).and_then(|p| p.start_token()).ok()?;
    Some(if cfg!(target_os = "macos") {
        format!("u:{t}")
    } else {
        format!("p:{t}")
    })
}

/// The live processes in session `sid` other than this one and the leader, that `keep`
/// accepts. Each handle reaches that process only.
fn members(sid: u32, keep: &dyn Fn(&Process) -> bool) -> Vec<Process> {
    let me = std::process::id();
    procs::list()
        .into_iter()
        .filter(|p| p.pid > 1 && p.pid != me && p.pid != sid && !p.zombie)
        .filter_map(|p| Process::open(p.pid).ok())
        .filter(|h| h.session().is_ok_and(|s| s == sid) && keep(h))
        .collect()
}

/// TERM to those that `find` finds, KILL to those left after `grace`; the pids signalled.
fn empty(
    find: &dyn Fn() -> Vec<Process>,
    grace: Duration,
    signalled: &mut std::collections::BTreeSet<u32>,
) {
    let first = find();
    if first.is_empty() {
        return;
    }
    for p in &first {
        if p.signal(libc::SIGTERM).is_ok() {
            signalled.insert(p.pid());
        }
    }
    wait_while(grace, || !find().is_empty());
    for p in find() {
        if p.signal(libc::SIGKILL).is_ok() {
            signalled.insert(p.pid());
        }
    }
    wait_while(KILL_WAIT, || !find().is_empty());
}

fn wait_while(limit: Duration, mut busy: impl FnMut() -> bool) {
    let end = Instant::now() + limit;
    while Instant::now() < end && busy() {
        std::thread::sleep(POLL);
    }
}

/// `drain SID GRACE NONCE`: run by the session's own leader, which lives, so every member
/// is its command's. Whether none is left.
fn drain(sid: u32, grace: Duration, nonce: &str) -> bool {
    if sid <= 1 {
        return true;
    }
    let find = || {
        let mut found = members(sid, &|_| true);
        // One that left the session still has the nonce. So has the leader, which goes on.
        found.extend(
            nonce_carriers(nonce)
                .into_iter()
                .filter(|p| p.pid() != sid && !p.session().is_ok_and(|s| s == sid)),
        );
        found
    };
    empty(&find, grace, &mut Default::default());
    find().is_empty()
}

/// What a kill did: the processes it signalled, and the command's that still run.
#[derive(Debug, PartialEq, Eq)]
struct Killed {
    killed: usize,
    left: usize,
}

impl std::fmt::Display for Killed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "killed={} left={}", self.killed, self.left)
    }
}

/// `kill SID LEADER NONCE GRACE`. A `sid` that is no session leaves the nonce, which the
/// session's leader carries too.
fn kill(sid: u32, leader: &str, nonce: &str, grace: Duration) -> Killed {
    if sid <= 1 {
        return kill_nonce(nonce);
    }
    let lives = || !leader.is_empty() && token(sid).is_some_and(|t| t == leader);
    let mut signalled = std::collections::BTreeSet::new();
    // Decided once: a stopped leader keeps its session the command's.
    let ours = lives();
    if ours && let Ok(p) = Process::open(sid) {
        let _ = p.signal(libc::SIGSTOP);
    }
    let keep = |p: &Process| ours || p.carries(NONCE_ENV, nonce).unwrap_or(false);
    empty(&|| members(sid, &keep), grace, &mut signalled);
    if lives()
        && let Ok(p) = Process::open(sid)
        && p.signal(libc::SIGKILL).is_ok()
    {
        signalled.insert(sid);
        wait_while(KILL_WAIT, || lives() && running(sid));
    }
    // cap starts its command in a session of its own. The nonce still names it.
    let killed = signalled.len() + kill_carriers(nonce);
    let mut left: std::collections::BTreeSet<u32> =
        members(sid, &keep).iter().map(Process::pid).collect();
    left.extend(nonce_carriers(nonce).iter().map(Process::pid));
    if lives() && running(sid) {
        left.insert(sid);
    }
    Killed {
        killed,
        left: left.len(),
    }
}

/// `kill-nonce NONCE`: for a record that does not name its session.
fn kill_nonce(nonce: &str) -> Killed {
    Killed {
        killed: kill_carriers(nonce),
        left: nonce_carriers(nonce).len(),
    }
}

/// The nonce in the name of the record at `path`, where the file exists.
fn record_nonce(path: &str) -> Option<&str> {
    let path = std::path::Path::new(path);
    let nonce = path.file_stem()?.to_str()?;
    (valid_nonce(nonce) && path.is_file()).then_some(nonce)
}

/// Whether `pid` is a process that has not exited: a zombie writes nothing.
fn running(pid: u32) -> bool {
    procs::list().iter().any(|p| p.pid == pid && !p.zombie)
}

/// The session id and leader token of the record of `nonce` at `path`.
fn read_record(path: &str, nonce: &str) -> Option<(u32, String)> {
    let mut raw = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(RECORD_READ)
        .read_to_end(&mut raw)
        .ok()?;
    parse_record(&raw, nonce)
}

/// A record's session id and leader token. `None` unless it is whole, of `nonce` and of a
/// session.
fn parse_record(raw: &[u8], nonce: &str) -> Option<(u32, String)> {
    let v: serde_json::Value = serde_json::from_slice(raw).ok()?;
    if v["nonce"] != nonce {
        return None;
    }
    let c = &v["container"];
    let sid = u32::try_from(c["sid"].as_u64()?).ok()?;
    Some((sid, c["leader"].as_str().unwrap_or("").to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONCE: &str = "0123456789abcdef0123456789abcdef";

    #[test]
    fn a_record_names_its_session_or_none() {
        let rec = format!(
            r#"{{"nonce":"{NONCE}","what":"step","owner":"1.2","container":{{"kind":"session","sid":4242,"leader":"p:99"}},"roots":[]}}"#
        );
        assert_eq!(
            parse_record(rec.as_bytes(), NONCE),
            Some((4242, "p:99".into()))
        );
        let job = format!(
            r#"{{"nonce":"{NONCE}","what":"step","owner":"1.2","container":{{"kind":"job_object","name":"x"}},"roots":[]}}"#
        );
        let other = rec.replace(NONCE, "f123456789abcdef0123456789abcdef");
        for bad in [&job, &other, "{\"nonce\":", "{}", "null", ""] {
            assert_eq!(parse_record(bad.as_bytes(), NONCE), None, "{bad}");
        }
    }

    #[test]
    fn unknown_operations_and_bad_arguments_are_refused() {
        let run = |a: &[&str]| main(a.iter().map(OsString::from));
        assert_eq!(run(&[]), 2);
        assert_eq!(run(&["nothing"]), 2);
        assert_eq!(run(&["session"]), 2);
        assert_eq!(run(&["session", NONCE]), 2);
        assert_eq!(run(&["session", "/bin/sh", "-c", "exit 0"]), 2);
        assert_eq!(run(&["drain", "x", "5", NONCE]), 2);
        assert_eq!(run(&["drain", "42", "5"]), 2);
        assert_eq!(run(&["kill", "42", "", NONCE, "soon"]), 2);
        assert_eq!(run(&["kill", "42", "", "not a nonce", "5"]), 2);
        assert_eq!(run(&["kill-record", "/nonexistent", "x"]), 2);
        assert_eq!(run(&["kill-record", "/nonexistent/record.json", "5"]), 1);
        let absent = format!("/nonexistent/{NONCE}.json");
        assert_eq!(run(&["kill-record", &absent, "5"]), 1);
        assert_eq!(run(&["kill-nonce", "not a nonce"]), 2);
        assert_eq!(run(&["sync", ""]), 2);
        assert_eq!(run(&["sync", "/nonexistent/record.part"]), 1);
    }

    #[test]
    fn the_probe_names_protocol_os_and_arch() {
        assert_eq!(
            probe_line("linux", "x86_64"),
            "hgl-ai-remote-helper protocol=5 os=linux arch=x86_64"
        );
    }
}
