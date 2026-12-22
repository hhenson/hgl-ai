//! A CLI call apart from a turn, as in `seat-agy` (#2804). A helper the CLI leaves
//! behind can hold its pipes open, so its exit ends the call and takes the rest of its
//! process group with it.
use hgl_ai_kit::adaptor::proc::{self, TreeId};
use std::{
    io,
    process::{Command, ExitStatus},
    time::Duration,
};

/// How long to wait for a killed group to be gone.
const GONE: Duration = Duration::from_secs(5);

/// A CLI from `unattended::command`, which leads its own session and group.
pub(super) struct Cli {
    pub child: tokio::process::Child,
    group: Option<i32>,
}

impl Cli {
    pub fn spawn(cmd: Command) -> io::Result<Self> {
        let child = tokio::process::Command::from(cmd)
            .kill_on_drop(true)
            .spawn()?;
        let group = child
            .id()
            .and_then(|p| i32::try_from(p).ok())
            .filter(|g| *g > 1);
        Ok(Cli { child, group })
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
            proc::reap(&tree, Duration::ZERO, GONE).await;
        }
    }
}

/// A cancelled call leaves no helper either.
impl Drop for Cli {
    fn drop(&mut self) {
        self.signal();
    }
}
