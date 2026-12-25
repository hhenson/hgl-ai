//! A bounded CLI call apart from a turn, as in `seat-agy` (#2804). A helper the CLI
//! leaves behind can hold its pipes open, so its exit ends the call and takes the rest
//! of its process group with it.
use hgl_ai_kit::adaptor::proc::{self, TreeId};
use std::{
    io,
    process::{Command, ExitStatus},
    time::Duration,
};
use tokio::io::{AsyncRead, AsyncReadExt as _};

/// How long the cleanup after a CLI's exit may take, by `[seat-claude]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
            self.reap().await;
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
        if let Some((tree, gone)) = reap_plan(self.child.id().is_some(), self.group, self.gone) {
            proc::reap(&tree, Duration::ZERO, gone).await;
        }
    }
}

fn reap_plan(alive: bool, group: Option<i32>, gone: Duration) -> Option<(TreeId, Duration)> {
    let pgid = alive.then_some(group).flatten();
    pgid.map(|pgid| {
        (
            TreeId {
                marker: None,
                pgid: Some(pgid),
            },
            gone,
        )
    })
}

/// A cancelled call leaves no helper either.
impl Drop for Cli {
    fn drop(&mut self) {
        self.signal();
    }
}

#[derive(Debug)]
pub(super) enum Failure {
    Start(io::Error),
    Read(io::Error),
    Wait(io::Error),
    TooLarge,
    TimedOut,
}

/// Run `cmd` to its exit within `timeout`: whether it succeeded, and at most
/// `limit` bytes of stdout. The cleanup after the exit is bounded by `cleanup`.
pub(super) async fn output(
    cmd: Command,
    limit: usize,
    timeout: Duration,
    cleanup: Cleanup,
) -> Result<(bool, Vec<u8>), Failure> {
    let mut cli = Cli::spawn(cmd, cleanup).map_err(Failure::Start)?;
    let mut stdout = cli.child.stdout.take().expect("piped");
    let mut bytes = Vec::new();
    let exited = tokio::time::timeout(timeout, async {
        tokio::select! {
            read = read(&mut stdout, &mut bytes, limit) => {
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
    drain(&mut stdout, &mut bytes, limit, cleanup.drain).await?;
    Ok((status.success(), bytes))
}

async fn drain(
    stdout: &mut (impl AsyncRead + Unpin),
    bytes: &mut Vec<u8>,
    limit: usize,
    wait: Duration,
) -> Result<(), Failure> {
    if let Ok(read) = tokio::time::timeout(wait, read(stdout, bytes, limit)).await {
        read?;
    }
    Ok(())
}

// read_buf keeps what it read when the call is cancelled.
async fn read(
    stdout: &mut (impl AsyncRead + Unpin),
    bytes: &mut Vec<u8>,
    limit: usize,
) -> Result<(), Failure> {
    while stdout.read_buf(bytes).await.map_err(Failure::Read)? > 0 {
        if bytes.len() > limit {
            return Err(Failure::TooLarge);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt as _;

    #[test]
    fn cleanup_defaults_and_reap_plan_propagate_gone_timeout() {
        let default = Cleanup::default();
        assert_eq!(default.gone, Duration::from_secs(5));
        assert_eq!(default.drain, Duration::from_secs(2));

        let gone = Duration::from_secs(9);
        let (tree, wait) = reap_plan(true, Some(42), gone).unwrap();
        assert_eq!(tree.pgid, Some(42));
        assert_eq!(tree.marker, None);
        assert_eq!(wait, gone);

        // Once waited, pgid is no longer signalled.
        assert!(reap_plan(false, Some(42), gone).is_none());
        assert!(reap_plan(true, None, gone).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn drain_honors_configured_timeout_and_keeps_read_bytes() {
        // A configured wait longer than the 2s default keeps reading across a virtual gap
        // and completes on EOF with all bytes retained.
        let (mut writer, mut reader) = tokio::io::duplex(64);
        let mut bytes = Vec::new();
        {
            let waiting = drain(&mut reader, &mut bytes, 4096, Duration::from_secs(7));
            tokio::pin!(waiting);
            writer.write_all(b"2.1.0 ").await.unwrap();
            tokio::select! {
                biased;
                res = &mut waiting => panic!("drain ended before EOF: {res:?}"),
                () = tokio::time::advance(Duration::from_secs(3)) => {}
            }
            writer.write_all(b"(Claude Code)\n").await.unwrap();
            drop(writer);
            waiting.await.unwrap();
        }
        assert_eq!(bytes, b"2.1.0 (Claude Code)\n");

        // A still-open writer does not hang drain once virtual time passes the configured
        // wait, and bytes read earlier are kept.
        let (mut writer, mut reader) = tokio::io::duplex(64);
        writer.write_all(b"kept\n").await.unwrap();
        let mut bytes = Vec::new();
        {
            let waiting = drain(&mut reader, &mut bytes, 4096, Duration::from_secs(1));
            tokio::pin!(waiting);
            tokio::select! {
                biased;
                res = &mut waiting => panic!("drain ended while pipe stayed open: {res:?}"),
                () = std::future::ready(()) => {}
            }
            tokio::time::advance(Duration::from_secs(2)).await;
            waiting.await.unwrap();
        }
        assert_eq!(bytes, b"kept\n");
        drop(writer);

        // EOF finishes immediately without advancing virtual time.
        let (mut writer, mut reader) = tokio::io::duplex(64);
        writer.write_all(b"done\n").await.unwrap();
        drop(writer);
        let mut bytes = Vec::new();
        {
            let waiting = drain(&mut reader, &mut bytes, 4096, Duration::from_secs(9));
            tokio::pin!(waiting);
            tokio::select! {
                biased;
                res = &mut waiting => res.unwrap(),
                () = std::future::ready(()) => panic!("drain did not finish at EOF"),
            }
        }
        assert_eq!(bytes, b"done\n");

        // Output exceeding the bound still fails during drain.
        let (mut writer, mut reader) = tokio::io::duplex(64);
        writer.write_all(b"12345").await.unwrap();
        let mut bytes = Vec::new();
        let err = drain(&mut reader, &mut bytes, 4, Duration::from_secs(9)).await;
        assert!(matches!(err.unwrap_err(), Failure::TooLarge));
        drop(writer);
    }
}
