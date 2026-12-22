//! A bounded CLI call apart from a turn: `login`, `--version`, `models` and
//! `/usage`. A helper the CLI leaves behind can hold its pipes open, so its
//! exit ends the call and takes the rest of its process group with it (#2804).
use hgl_ai_kit::adaptor::proc::{self, TreeId};
use std::{
    io,
    process::{Command, ExitStatus},
    time::Duration,
};
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::process::{ChildStderr, ChildStdout};

/// How long the cleanup after a CLI's exit may take, by `[seat-agy]`.
#[derive(Debug, Clone, Copy)]
pub struct Cleanup {
    /// `cleanup_timeout`: for a killed group to be gone.
    pub gone: Duration,
    /// `drain_timeout`: for output that stays open after the exit, as in the
    /// kit's `proc::run`. Only a helper that left the group can still hold it.
    pub drain: Duration,
}

impl Default for Cleanup {
    fn default() -> Self {
        Cleanup {
            gone: Duration::from_secs(5),
            drain: Duration::from_secs(2),
        }
    }
}

/// A CLI from `unattended::command`, which leads its own session and group.
pub(super) struct Cli {
    pub child: tokio::process::Child,
    group: Option<i32>,
    gone: Duration,
}

impl Cli {
    pub fn spawn(cmd: Command, cleanup: Cleanup) -> io::Result<Self> {
        let child = tokio::process::Command::from(cmd)
            .kill_on_drop(true)
            .spawn()?;
        let group = child
            .id()
            .and_then(|p| i32::try_from(p).ok())
            .filter(|g| *g > 1);
        Ok(Cli {
            child,
            group,
            gone: cleanup.gone,
        })
    }

    /// Wait for the exit and leave the CLI to be waited for: until then its
    /// id, which is its group's, cannot name another process. Can be cancelled.
    pub async fn exited(&self) -> io::Result<()> {
        use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};
        use tokio::signal::unix::{SignalKind, signal};
        let id = self.child.id().and_then(|p| i32::try_from(p).ok());
        let Some(pid) = id.and_then(Pid::from_raw) else {
            return Ok(());
        };
        let look = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT | WaitIdOptions::NOHANG;
        let mut changed = signal(SignalKind::child())?;
        while waitid(WaitId::Pid(pid), look)?.is_none() {
            changed.recv().await;
        }
        Ok(())
    }

    /// Wait for the exit, end what is left of the group, then release the
    /// CLI's id. Can be cancelled and called again.
    pub async fn wait(&mut self) -> io::Result<ExitStatus> {
        if self.child.id().is_some() {
            self.exited().await?;
            self.reap().await;
        }
        self.child.wait().await
    }

    /// End the CLI with its whole group.
    pub async fn kill(&mut self) {
        self.signal();
        let _ = self.child.start_kill();
        if self.wait().await.is_err() {
            let _ = self.child.wait().await;
        }
    }

    /// Kill the group while the CLI is not yet waited for, so it is still its own.
    fn signal(&self) {
        if self.child.id().is_some()
            && let Some(g) = self.group
        {
            // SAFETY: killpg(2) only sends a signal.
            unsafe { libc::killpg(g, libc::SIGKILL) };
        }
    }

    async fn reap(&self) {
        if self.group.is_some() {
            let tree = TreeId {
                marker: None,
                pgid: self.group,
            };
            proc::reap(&tree, Duration::ZERO, self.gone).await;
        }
    }
}

/// A cancelled call leaves no helper either.
impl Drop for Cli {
    fn drop(&mut self) {
        self.signal();
    }
}

pub(super) enum Failure {
    Start(io::Error),
    Read(io::Error),
    Wait(io::Error),
    TooLarge,
    TimedOut,
}

pub(super) struct Output {
    pub ok: bool,
    pub stdout: Vec<u8>,
    /// Empty unless the command has it piped.
    pub stderr: Vec<u8>,
}

/// Run `cmd` to its exit within `timeout`: whether it succeeded, and at most
/// `limit` bytes of each output. The cleanup after the exit is bounded by `cleanup`.
pub(super) async fn output(
    cmd: Command,
    limit: usize,
    timeout: Duration,
    cleanup: Cleanup,
) -> Result<Output, Failure> {
    let mut cli = Cli::spawn(cmd, cleanup).map_err(Failure::Start)?;
    let mut pipes = (
        cli.child.stdout.take().expect("piped"),
        cli.child.stderr.take(),
    );
    let mut bytes = (Vec::new(), Vec::new());
    let exited = tokio::time::timeout(timeout, async {
        tokio::select! {
            read = read(&mut pipes, &mut bytes, limit) => {
                read?;
                cli.exited().await
            }
            exited = cli.exited() => exited,
        }
        .map_err(Failure::Wait)
    })
    .await
    .unwrap_or(Err(Failure::TimedOut));
    if let Err(e) = exited {
        cli.kill().await;
        return Err(e);
    }
    let status = cli.wait().await.map_err(Failure::Wait)?;
    // What the CLI wrote before its exit is still in the pipe.
    if let Ok(read) = tokio::time::timeout(cleanup.drain, read(&mut pipes, &mut bytes, limit)).await
    {
        read?;
    }
    let (stdout, stderr) = bytes;
    Ok(Output {
        ok: status.success(),
        stdout,
        stderr,
    })
}

async fn read(
    (stdout, stderr): &mut (ChildStdout, Option<ChildStderr>),
    (out, err): &mut (Vec<u8>, Vec<u8>),
    limit: usize,
) -> Result<(), Failure> {
    let errors = async {
        match stderr {
            Some(pipe) => fill(pipe, err, limit).await,
            None => Ok(()),
        }
    };
    tokio::try_join!(fill(stdout, out, limit), errors).map(|_| ())
}

// read_buf keeps what it read when the call is cancelled.
async fn fill(
    pipe: &mut (impl AsyncRead + Unpin),
    bytes: &mut Vec<u8>,
    limit: usize,
) -> Result<(), Failure> {
    while pipe.read_buf(bytes).await.map_err(Failure::Read)? > 0 {
        if bytes.len() > limit {
            return Err(Failure::TooLarge);
        }
    }
    Ok(())
}
