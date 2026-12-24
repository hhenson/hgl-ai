//! `status` and `check` end once their caller has gone. The deploy login cannot kill a
//! process of root, so it holds one end of a socket. The end of that, any data on it or an
//! error ends the verb. The socket carries no argument.
use anyhow::{Context as _, Result};
use std::io::{Error, ErrorKind, Read as _, Write as _};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt as _;
use std::process::{Command, Stdio};
use std::sync::mpsc;

/// The exit status of a verb that was cancelled.
pub const CANCELLED: i32 = 124;

/// Run `command` in a process group of its own while `peer` is open. Its exit status.
pub fn run(mut peer: UnixStream, command: &mut Command) -> Result<i32> {
    // Fails if the caller has gone, and then nothing starts.
    peer.write_all(b".").context("the caller has gone")?;
    eprintln!("deploy: supervised");
    let mut child = command.stdin(Stdio::null()).process_group(0).spawn()?;
    let pid = child.id();
    let (ended, first) = mpsc::channel();
    let cancelled = ended.clone();
    std::thread::spawn(move || {
        let _ = peer.read(&mut [0]);
        let _ = cancelled.send(true);
    });
    std::thread::spawn(move || {
        await_exit(pid);
        let _ = ended.send(false);
    });
    if first.recv().unwrap_or(true) {
        // SAFETY: the child leads this group and is not reaped, so its ID is still its own.
        unsafe { libc::killpg(pid as libc::pid_t, libc::SIGKILL) };
        child.wait()?;
        return Ok(CANCELLED);
    }
    Ok(child.wait()?.code().unwrap_or(1))
}

/// Wait for the end of a child without reaping it.
fn await_exit(pid: u32) {
    loop {
        // SAFETY: all zeros is a valid value, which the call fills in.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let flags = libc::WEXITED | libc::WNOWAIT;
        // SAFETY: `info` outlives the call.
        let done = unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, &raw mut info, flags) };
        if done == 0 || Error::last_os_error().kind() != ErrorKind::Interrupted {
            return;
        }
    }
}
