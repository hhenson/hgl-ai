//! Hold the process group ID until Git exits and both transport pipes close.
use std::io::{self, Read};
use std::os::unix::process::CommandExt;
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const SETTING: &str = "HGL_TREE_GIT_TIMEOUT_SECS";

pub(crate) fn output(command: &mut Command) -> io::Result<Output> {
    let configured = command
        .get_envs()
        .find(|(key, _)| *key == SETTING)
        .map(|(_, v)| v.map(ToOwned::to_owned))
        .unwrap_or_else(|| std::env::var_os(SETTING));
    let secs = match configured {
        None => 600,
        Some(v) => v
            .to_str()
            .and_then(|s| s.parse::<std::num::NonZeroU32>().ok())
            .map(std::num::NonZeroU32::get)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, format!("invalid {SETTING}"))
            })?,
    };
    let limit = Duration::from_secs(secs.into());
    let mut child = command
        .process_group(0)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let pid = child.id();
    let start = Instant::now();
    let result = std::thread::scope(|scope| {
        let (send, receive) = mpsc::channel();
        let collect = || -> io::Result<_> {
            drain(child.stdout.take().unwrap(), send.clone(), Event::Stdout)?;
            drain(child.stderr.take().unwrap(), send.clone(), Event::Stderr)?;
            std::thread::Builder::new().spawn_scoped(scope, move || {
                let _ = send.send(exited(pid).map(|()| Event::Exit));
            })?;
            let (mut stdout, mut stderr) = (None, None);
            let mut done = false;
            while !done || stdout.is_none() || stderr.is_none() {
                match receive
                    .recv_timeout(limit.saturating_sub(start.elapsed()))
                    .map_err(|err| match err {
                        mpsc::RecvTimeoutError::Timeout => {
                            io::Error::new(io::ErrorKind::TimedOut, "remote Git deadline expired")
                        }
                        mpsc::RecvTimeoutError::Disconnected => io::Error::other("lost Git output"),
                    })?? {
                    Event::Exit => done = true,
                    Event::Stdout(bytes) => stdout = Some(bytes),
                    Event::Stderr(bytes) => stderr = Some(bytes),
                }
            }
            Ok((stdout.unwrap(), stderr.unwrap()))
        };
        collect().inspect_err(|_| {
            // SAFETY: the unreaped group leader still owns this ID.
            unsafe {
                libc::killpg(pid as libc::pid_t, libc::SIGKILL);
            }
        })
    });
    let status = child.wait()?;
    let (stdout, stderr) = result?;
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

enum Event {
    Exit,
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
}

// A helper that escaped the group and inherited a pipe cannot hold the caller.
fn drain(
    mut pipe: impl Read + Send + 'static,
    send: mpsc::Sender<io::Result<Event>>,
    event: fn(Vec<u8>) -> Event,
) -> io::Result<()> {
    std::thread::Builder::new().spawn(move || {
        let mut bytes = Vec::new();
        let _ = send.send(pipe.read_to_end(&mut bytes).map(|_| event(bytes)));
    })?;
    Ok(())
}

fn exited(pid: u32) -> io::Result<()> {
    loop {
        let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::uninit();
        // SAFETY: waitid writes info. WNOWAIT pins the PID until child.wait().
        let rc = unsafe {
            libc::waitid(
                libc::P_PID,
                pid,
                info.as_mut_ptr(),
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if rc == 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}
