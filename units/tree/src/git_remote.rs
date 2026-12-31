//! Hold the process group ID until Git exits and both transport pipes close.
use rustix::event::{PollFd, PollFlags, poll};
use rustix::io::retry_on_intr;
use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, waitid};
use std::io::{self, BufRead, BufReader, Read};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const SETTING: &str = "HGL_TREE_GIT_TIMEOUT_SECS";

#[cfg(all(test, feature = "integration"))]
thread_local! {
    pub(crate) static EXPIRE_AFTER: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const {std::cell::Cell::new(None)};
}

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
    let (cancel, stop) = UnixStream::pair()?;
    let mut child = command
        .process_group(0)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let pid = Pid::from_raw(child.id() as i32).expect("positive child PID");
    let start = Instant::now();
    let result = std::thread::scope(|scope| {
        let (send, receive) = mpsc::channel();
        let collect = || -> io::Result<_> {
            let stdout = child.stdout.take().unwrap();
            let stderr = child.stderr.take().unwrap();
            let stop = &stop;
            let out = send.clone();
            let err = send.clone();
            std::thread::Builder::new().spawn_scoped(scope, move || {
                let _ = out.send(drain(stdout, stop).map(Event::Stdout));
            })?;
            std::thread::Builder::new().spawn_scoped(scope, move || {
                let _ = err.send(drain(stderr, stop).map(Event::Stderr));
            })?;
            std::thread::Builder::new().spawn_scoped(scope, move || {
                // NOWAIT pins the group ID until cancellation is disarmed.
                let flags = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT;
                let result = retry_on_intr(|| waitid(WaitId::Pid(pid), flags));
                let _ = send.send(result.map(|_| Event::Exit).map_err(io::Error::from));
            })?;
            #[cfg(all(test, feature = "integration"))]
            let limit = EXPIRE_AFTER.with(|hook| match hook.take() {
                Some(ready) => {
                    ready();
                    Duration::ZERO
                }
                None => limit,
            });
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
        let result = collect();
        if result.is_err() {
            let _ = kill_process_group(pid, Signal::KILL);
        }
        // Wake both readers even if a helper left the group with a pipe.
        drop(cancel);
        result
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

/// Each pipe has a single reader. Read at most one buffer per readiness
/// event so even a continuously writing helper cannot starve cancellation.
fn drain(pipe: impl Read + AsFd, stop: &UnixStream) -> io::Result<Vec<u8>> {
    let mut reader = BufReader::new(pipe);
    let mut bytes = Vec::new();
    loop {
        let mut fds = [
            PollFd::new(reader.get_ref(), PollFlags::IN),
            PollFd::new(stop, PollFlags::IN),
        ];
        retry_on_intr(|| poll(&mut fds, None))?;
        if !fds[1].revents().is_empty() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let chunk = match reader.fill_buf() {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            other => other?,
        };
        if chunk.is_empty() {
            return Ok(bytes);
        }
        let count = chunk.len();
        bytes.extend_from_slice(chunk);
        reader.consume(count);
    }
}

crate::integration_items!("src_git_remote.rs");
