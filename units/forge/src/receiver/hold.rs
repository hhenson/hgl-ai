//! Hold the forge's database and the source branch from Git's `prepared` phase
//! until the push has committed or aborted.
//!
//! A hook ends before Git commits, so a second process keeps the locks. The
//! `committed` or `aborted` hook tells it to let go. It also lets go when the
//! push is gone: Git can then commit nothing more.
use super::{Config, Land, Place, facts, hub, wait};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{BufRead, BufReader, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{
            net::{UnixListener, UnixStream},
            process::CommandExt,
        },
    },
    path::PathBuf,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    time::Duration,
};

#[derive(Serialize, Deserialize)]
pub(super) struct Request {
    pub dir: PathBuf,
    pub repo: u64,
    pub land: Land,
}

const HELD: &str = "held";

/// Where the push's holder listens. A socket's address has room for about 100
/// bytes and the state directory's path can be longer, so the address goes
/// through a descriptor of that directory. It is valid while the file is open.
fn socket(place: &Place) -> Result<(File, PathBuf)> {
    let dir = File::open(&place.state)?;
    let path = format!("/proc/self/fd/{}/{}.sock", dir.as_raw_fd(), place.push);
    Ok((dir, path.into()))
}

/// Run by the `prepared` hook. Returns once everything is held and checked.
pub(super) fn start(place: &Place, ask: &Request) -> Result<()> {
    let mut child = Command::new(std::env::current_exe()?)
        .args(["receive", "--config"])
        .arg(&place.file)
        .arg("--state")
        .arg(&place.state)
        .args(["--push", &place.push.to_string(), "hold"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        // The push must not wait for this process to close its error stream.
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?;
    let mut stdin = child.stdin.take().context("no pipe")?;
    stdin.write_all(serde_json::to_string(ask)?.as_bytes())?;
    drop(stdin);
    let mut out = child.stdout.take().context("no pipe")?;
    let limit = wait(&place.config()?.check_limit)?;
    if ready([out.as_raw_fd()], limit)?.is_none() {
        // Its own processes let go when their input ends with it.
        child.kill()?;
        child.wait()?;
        bail!("refused: the check took too long");
    }
    let mut said = String::new();
    BufReader::new(&mut out).read_line(&mut said)?;
    ensure!(said.trim() == HELD, "refused: {}", said.trim());
    Ok(())
}

/// Run by the `committed` or `aborted` hook. Returns once the locks are gone,
/// so that the forge's own work after the push never waits for them.
pub(super) fn release(place: &Place) -> Result<()> {
    // Most transactions hold nothing.
    let (_dir, path) = socket(place)?;
    if let Ok(mut line) = UnixStream::connect(path) {
        line.read_to_end(&mut Vec::new())?;
    }
    Ok(())
}

/// A Git transaction on the source branch that only verifies it. While it is
/// prepared, no push, edit, deletion or rename can change the branch.
struct SourceLock {
    child: Child,
    ask: Option<ChildStdin>,
    say: BufReader<ChildStdout>,
}

impl SourceLock {
    fn take(cfg: &Config, at: &facts::Binding, head: &str) -> Result<Self> {
        let ms = wait(&cfg.source_wait)?.as_millis();
        let mut child = facts::git_in(&at.dir)
            .args(["-c", &format!("core.filesRefLockTimeout={ms}")])
            .args(["update-ref", "--stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let mut lock = Self {
            ask: child.stdin.take(),
            say: BufReader::new(child.stdout.take().context("no pipe")?),
            child,
        };
        let ask = lock.ask.as_mut().context("no pipe")?;
        write!(ask, "start\nverify {} {head}\nprepare\n", at.branch)?;
        ask.flush()?;
        for want in ["start: ok", "prepare: ok"] {
            let mut line = String::new();
            lock.say.read_line(&mut line)?;
            ensure!(
                line.trim() == want,
                "the head moved, or its branch is in use"
            );
        }
        Ok(lock)
    }
}

impl Drop for SourceLock {
    // Git gives up a prepared transaction when its input ends.
    fn drop(&mut self) {
        drop(self.ask.take());
        let _ = self.child.wait();
    }
}

fn pidfd(pid: u32) -> Result<OwnedFd> {
    // SAFETY: the call takes two integers and returns a new descriptor or -1.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, libc::pid_t::try_from(pid)?, 0) };
    ensure!(fd >= 0, "the push is gone");
    // SAFETY: the kernel just returned this descriptor and nothing else owns it.
    Ok(unsafe { OwnedFd::from_raw_fd(i32::try_from(fd)?) })
}

fn signal(push: &OwnedFd, signal: i32) {
    // SAFETY: the descriptor is open; a null siginfo asks for the default.
    unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            push.as_raw_fd(),
            signal,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        );
    }
}

/// Which descriptor is ready first, or `None` when the time is over.
fn ready<const N: usize>(fds: [i32; N], limit: Duration) -> Result<Option<usize>> {
    let mut fds = fds.map(|fd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    });
    // SAFETY: `fds` holds N valid entries for the length of the call.
    let n = unsafe {
        libc::poll(
            fds.as_mut_ptr(),
            N as libc::nfds_t,
            i32::try_from(limit.as_millis())?,
        )
    };
    ensure!(n >= 0, "poll: {}", std::io::Error::last_os_error());
    Ok(fds.iter().position(|f| f.revents != 0))
}

pub(super) fn serve(place: &Place, text: &str) -> Result<()> {
    match held(place, text) {
        Ok(()) => Ok(()),
        // The `prepared` hook reads one line. The locks are already gone.
        Err(err) => {
            println!("{}", format!("{err:#}").replace('\n', " "));
            bail!("not held")
        }
    }
}

fn held(place: &Place, text: &str) -> Result<()> {
    let ask: Request = serde_json::from_str(text)?;
    let land = &ask.land;
    let cfg = place.config()?;
    let limit = wait(&cfg.hold_limit)?;
    let push = pidfd(place.push)?;
    let hub_wait = wait(&cfg.hub_wait)?;
    let runtime = hub::runtime()?;
    // Connect first: an absent hub then costs the forge no waiting.
    let reader = match &land.rules {
        Some(_) => Some(hub::within(&runtime, hub_wait, hub::Reader::open(&cfg))?),
        None => None,
    };
    // Every write of the forge waits from here: rebinding, dismissal, labels.
    let mut db = facts::Database::open(&cfg, "BEGIN IMMEDIATE")?;
    let at = facts::bind(&mut db, &cfg, &ask.dir, ask.repo, land.pr)?;
    let source = SourceLock::take(&cfg, &at, &land.head)?;
    at.source(&mut db, ask.repo, land.pr, land.issues())?
        .require(land)?;
    // The hub shares no transaction with Git, so it is read last. A write that
    // it stored before this read refuses the attempt; a later one follows it.
    if let (Some(rules), Some(reader)) = (&land.rules, reader) {
        rules.settings_unchanged(&cfg)?;
        hub::within(&runtime, hub_wait, reader.unchanged(&rules.hub))?;
    }
    drop(runtime);
    let (_dir, path) = socket(place)?;
    // Left by a holder that was killed. The number is free, so its push ended.
    let _ = std::fs::remove_file(&path);
    let line = UnixListener::bind(&path)?;
    println!("{HELD}");
    std::io::stdout().flush()?;
    let mut end = [libc::SIGTERM, libc::SIGKILL].into_iter();
    let told = loop {
        match ready([line.as_raw_fd(), push.as_raw_fd()], limit)? {
            Some(0) => break Some(line.accept()?),
            Some(_) => break None,
            // Never let go of a push that can still commit. End it first.
            None => signal(&push, end.next().unwrap_or(libc::SIGKILL)),
        }
    };
    drop(source);
    drop(db);
    let _ = std::fs::remove_file(&path);
    // Closing the connection is the answer to the hook.
    drop(told);
    Ok(())
}
