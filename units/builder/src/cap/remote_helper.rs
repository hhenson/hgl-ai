//! The remote helper of a POSIX proxy remote (docs/build.md §2a, BUILD-19, hgl-ai#1445).
//!
//! A remote `sh` has no session tool on macOS and no process table a shell can read
//! there, so the proxy stages its own binary under `work_dir/bin` and runs it as
//! `<helper> __remote-helper <op> ...` ([`ARG`]). The hgl-ai binary dispatches [`ARG`]
//! to [`main`] before it parses its command line; nothing here needs a runtime, a
//! configuration or the hub. Processes are read through [`crate::procs`]: `/proc`
//! on Linux, libproc on macOS.
//!
//! - `session PROG ARGS...`: run PROG as the leader of a new session (`sid == pid`). A
//!   process group leader cannot start a session, so it starts PROG in a child that does,
//!   waits, and exits with the child's status (`128 + signal` for a signal).
//! - `token PID`: print the start token of PID, the `leader` of a session record:
//!   `p:<starttime>` (Linux) or `u:<unique id>` (macOS). Exit 1 when it cannot be read.
//! - `drain SID GRACE`: from inside the live session SID, TERM every other member, KILL
//!   what is left after GRACE seconds. Exit 1 if some still run.
//! - `kill SID LEADER NONCE GRACE`: the takeover's kill of a recorded session; prints
//!   `killed=<n> left=<n>`, `left` the command's processes that still run. A process is
//!   signalled only on proof: the recorded leader lives with its token, or the process
//!   carries `HGL_AI_RECORD=<NONCE>` (Linux), in any session. A live leader is stopped
//!   first and killed last.
//! - `kill-record PATH GRACE`: `kill` for the session of the record at PATH, or
//!   `kill-nonce` for the nonce in its name when the record is empty or cut off.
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
pub const PROTOCOL: u32 = 3;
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
        Some("session") if !rest.is_empty() => session(&rest[0], &rest[1..]),
        Some("token") => match text(0).parse().ok().and_then(token) {
            Some(t) => {
                println!("{t}");
                0
            }
            None => 1,
        },
        Some("drain") => match (text(0).parse(), seconds(text(1))) {
            (Ok(sid), Some(grace)) => i32::from(!drain(sid, grace)),
            _ => usage(),
        },
        Some("kill") => match (text(0).parse(), seconds(text(3))) {
            (Ok(sid), Some(grace)) => {
                println!("{}", kill(sid, text(1), text(2), grace));
                0
            }
            _ => usage(),
        },
        Some("kill-record") => match seconds(text(1)) {
            Some(grace) => match read_record(text(0)) {
                Some((sid, leader, nonce)) => {
                    println!("{}", kill(sid, &leader, &nonce, grace));
                    0
                }
                None => match torn_nonce(text(0)) {
                    Some(nonce) => {
                        println!("{}", kill_nonce(nonce));
                        0
                    }
                    None => {
                        eprintln!("hgl-ai: unreadable remote record");
                        1
                    }
                },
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

/// `session PROG ARGS...`.
fn session(prog: &OsStr, args: &[OsString]) -> i32 {
    use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
    let mut cmd = std::process::Command::new(prog);
    cmd.args(args);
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

/// TERM to `members`, KILL to those left after `grace`; the pids signalled.
fn empty(
    sid: u32,
    keep: &dyn Fn(&Process) -> bool,
    grace: Duration,
    signalled: &mut std::collections::BTreeSet<u32>,
) {
    let first = members(sid, keep);
    if first.is_empty() {
        return;
    }
    for p in &first {
        if p.signal(libc::SIGTERM).is_ok() {
            signalled.insert(p.pid());
        }
    }
    wait_while(grace, || !members(sid, keep).is_empty());
    for p in members(sid, keep) {
        if p.signal(libc::SIGKILL).is_ok() {
            signalled.insert(p.pid());
        }
    }
    wait_while(KILL_WAIT, || !members(sid, keep).is_empty());
}

fn wait_while(limit: Duration, mut busy: impl FnMut() -> bool) {
    let end = Instant::now() + limit;
    while Instant::now() < end && busy() {
        std::thread::sleep(POLL);
    }
}

/// `drain SID GRACE`: run by the session's own leader, which lives, so every member is
/// its command's. Whether none is left.
fn drain(sid: u32, grace: Duration) -> bool {
    if sid <= 1 {
        return true;
    }
    empty(sid, &|_| true, grace, &mut Default::default());
    members(sid, &|_| true).is_empty()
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

/// `kill SID LEADER NONCE GRACE`.
fn kill(sid: u32, leader: &str, nonce: &str, grace: Duration) -> Killed {
    if sid <= 1 || !valid_nonce(nonce) {
        return Killed { killed: 0, left: 0 };
    }
    let lives = || !leader.is_empty() && token(sid).is_some_and(|t| t == leader);
    let mut signalled = std::collections::BTreeSet::new();
    // Decided once: a stopped leader keeps its session the command's.
    let ours = lives();
    if ours && let Ok(p) = Process::open(sid) {
        let _ = p.signal(libc::SIGSTOP);
    }
    let keep = |p: &Process| ours || p.carries(NONCE_ENV, nonce).unwrap_or(false);
    empty(sid, &keep, grace, &mut signalled);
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
fn torn_nonce(path: &str) -> Option<&str> {
    let path = std::path::Path::new(path);
    let nonce = path.file_stem()?.to_str()?;
    (valid_nonce(nonce) && path.is_file()).then_some(nonce)
}

/// Whether `pid` is a process that has not exited: a zombie writes nothing.
fn running(pid: u32) -> bool {
    procs::list().iter().any(|p| p.pid == pid && !p.zombie)
}

/// The session id, leader token and nonce of the record at `path`.
fn read_record(path: &str) -> Option<(u32, String, String)> {
    let mut raw = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(RECORD_READ)
        .read_to_end(&mut raw)
        .ok()?;
    parse_record(&raw)
}

/// A record's session id (0 for another container), leader token and nonce.
fn parse_record(raw: &[u8]) -> Option<(u32, String, String)> {
    let v: serde_json::Value = serde_json::from_slice(raw).ok()?;
    let c = &v["container"];
    let sid = c["sid"]
        .as_u64()
        .and_then(|s| u32::try_from(s).ok())
        .unwrap_or(0);
    let leader = c["leader"].as_str().unwrap_or("").to_string();
    let nonce = v["nonce"].as_str().unwrap_or("").to_string();
    Some((sid, leader, nonce))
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
            parse_record(rec.as_bytes()),
            Some((4242, "p:99".into(), NONCE.into()))
        );
        let job = format!(
            r#"{{"nonce":"{NONCE}","what":"step","owner":"1.2","container":{{"kind":"job_object","name":"x"}},"roots":[]}}"#
        );
        assert_eq!(
            parse_record(job.as_bytes()),
            Some((0, String::new(), NONCE.into()))
        );
        assert_eq!(parse_record(b"{\"nonce\":"), None);
    }

    #[test]
    fn an_invalid_session_or_nonce_signals_nothing() {
        let nothing = Killed { killed: 0, left: 0 };
        assert_eq!(kill(0, "", NONCE, Duration::ZERO), nothing);
        assert_eq!(kill(1, "", NONCE, Duration::ZERO), nothing);
        assert_eq!(kill(4242, "", "not a nonce", Duration::ZERO), nothing);
    }

    #[test]
    fn unknown_operations_and_bad_arguments_are_refused() {
        let run = |a: &[&str]| main(a.iter().map(OsString::from));
        assert_eq!(run(&[]), 2);
        assert_eq!(run(&["nothing"]), 2);
        assert_eq!(run(&["session"]), 2);
        assert_eq!(run(&["drain", "x", "5"]), 2);
        assert_eq!(run(&["kill", "42", "", NONCE, "soon"]), 2);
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
            "hgl-ai-remote-helper protocol=3 os=linux arch=x86_64"
        );
    }
}
