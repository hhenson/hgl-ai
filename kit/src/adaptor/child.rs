//! A bounded CLI call apart from a turn. The CLI leads its own session; its exit
//! ends the call and any helper left in its process group or carrying its marker.

use std::io;
use std::process::{Command, ExitStatus};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::process::{ChildStderr, ChildStdout};

use super::proc::{self, TreeId};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cleanup {
    pub gone: Duration,
    pub drain: Duration,
}

impl Default for Cleanup {
    fn default() -> Self {
        Self {
            gone: Duration::from_secs(5),
            drain: Duration::from_secs(2),
        }
    }
}

pub struct Cli {
    // new-copy: exception: the four adaptors move to this shared code one by one after hgl-ai#8855.
    pub child: tokio::process::Child,
    group: Option<i32>,
    marker: Option<String>,
    gone: Duration,
}

impl Cli {
    pub fn spawn(cmd: Command, cleanup: Cleanup) -> io::Result<Self> {
        Self::spawn_inner(cmd, None, cleanup)
    }

    pub fn spawn_marked(cmd: Command, marker: String, cleanup: Cleanup) -> io::Result<Self> {
        Self::spawn_inner(cmd, Some(marker), cleanup)
    }

    fn spawn_inner(cmd: Command, marker: Option<String>, cleanup: Cleanup) -> io::Result<Self> {
        let child = tokio::process::Command::from(cmd)
            .kill_on_drop(true)
            .spawn()?;
        let group = child
            .id()
            .and_then(|pid| i32::try_from(pid).ok())
            .filter(|group| *group > 1);
        Ok(Self {
            child,
            group,
            marker,
            gone: cleanup.gone,
        })
    }

    /// Observe the exit without collecting the child. Can be cancelled.
    // new-copy: exception: the four adaptors move to this shared code one by one after hgl-ai#8855.
    pub async fn exited(&self) -> io::Result<()> {
        use tokio::signal::unix::{SignalKind, signal};

        let Some(pid) = self
            .child
            .id()
            .and_then(|pid| i32::try_from(pid).ok())
            .filter(|pid| *pid > 0)
        else {
            return Ok(());
        };
        let mut changed = signal(SignalKind::child())?;
        loop {
            let info = loop {
                let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
                // SAFETY: info is valid for writes and pid names this process's child.
                let result = unsafe {
                    libc::waitid(
                        libc::P_PID,
                        pid as libc::id_t,
                        &mut info,
                        libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
                    )
                };
                if result == 0 {
                    break info;
                }
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::EINTR) {
                    return Err(error);
                }
            };
            // SAFETY: waitid initialized info for this P_PID query.
            if unsafe { info.si_pid() } != 0 {
                return Ok(());
            }
            changed.recv().await;
        }
    }

    /// Wait for the exit, end what is left of the tree, then collect the CLI.
    // new-copy: exception: the four adaptors move to this shared code one by one after hgl-ai#8855.
    pub async fn wait(&mut self) -> io::Result<ExitStatus> {
        if self.child.id().is_some() {
            self.exited().await?;
            self.reap().await;
        }
        self.child.wait().await
    }

    pub async fn kill(&mut self) {
        self.signal();
        let _ = self.child.start_kill();
        if self.wait().await.is_err() {
            self.reap().await;
            let _ = self.child.wait().await;
        }
    }

    fn signal(&self) {
        if self.child.id().is_some()
            && let Some(group) = self.group
        {
            // SAFETY: killpg(2) only sends a signal.
            unsafe { libc::killpg(group, libc::SIGKILL) };
        }
    }

    async fn reap(&self) {
        if let Some((tree, gone)) = reap_plan(
            self.child.id().is_some(),
            self.group,
            self.marker.as_deref(),
            self.gone,
        ) {
            proc::reap(&tree, Duration::ZERO, gone).await;
        }
    }
}

impl Drop for Cli {
    fn drop(&mut self) {
        self.signal();
    }
}

// new-copy: exception: the four adaptors move to this shared code one by one after hgl-ai#8855.
fn reap_plan(
    alive: bool,
    group: Option<i32>,
    marker: Option<&str>,
    gone: Duration,
) -> Option<(TreeId, Duration)> {
    let pgid = alive.then_some(group).flatten();
    (pgid.is_some() || marker.is_some()).then(|| {
        (
            TreeId {
                marker: marker.map(str::to_owned),
                pgid,
            },
            gone,
        )
    })
}

#[derive(Debug)]
pub enum Failure {
    Start(io::Error),
    Read(io::Error),
    Wait(io::Error),
    TooLarge,
    TimedOut,
}

#[derive(Debug)]
pub struct Output {
    pub ok: bool,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Run to exit within `timeout`, with at most `limit` bytes of each output.
// new-copy: exception: the four adaptors move to this shared code one by one after hgl-ai#8855.
pub async fn output(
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
                cli.exited().await.map_err(Failure::Wait)
            }
            exited = cli.exited() => exited.map_err(Failure::Wait),
        }
    })
    .await
    .unwrap_or(Err(Failure::TimedOut));
    if let Err(error) = exited {
        cli.kill().await;
        return Err(error);
    }
    let status = cli.wait().await.map_err(Failure::Wait)?;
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

// new-copy: exception: the four adaptors move to this shared code one by one after hgl-ai#8855.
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

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt as _;

    #[test]
    fn cleanup_defaults_and_reap_plan_propagate_the_gone_timeout() {
        let default = Cleanup::default();
        assert_eq!(default.gone, Duration::from_secs(5));
        assert_eq!(default.drain, Duration::from_secs(2));

        let gone = Duration::from_secs(9);
        let (tree, wait) = reap_plan(true, Some(42), Some("m"), gone).unwrap();
        assert_eq!(tree.pgid, Some(42));
        assert_eq!(tree.marker.as_deref(), Some("m"));
        assert_eq!(wait, gone);

        let (tree, _) = reap_plan(false, Some(42), Some("m"), gone).unwrap();
        assert_eq!(tree.pgid, None);
        assert_eq!(tree.marker.as_deref(), Some("m"));
        assert!(reap_plan(false, Some(42), None, gone).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn fill_keeps_bytes_and_bounds_output() {
        let (mut writer, mut reader) = tokio::io::duplex(64);
        writer.write_all(b"version\n").await.unwrap();
        drop(writer);
        let mut bytes = Vec::new();
        fill(&mut reader, &mut bytes, 4096).await.unwrap();
        assert_eq!(bytes, b"version\n");

        let (mut writer, mut reader) = tokio::io::duplex(64);
        writer.write_all(b"12345").await.unwrap();
        let mut bytes = Vec::new();
        let error = fill(&mut reader, &mut bytes, 4).await;
        assert!(matches!(error, Err(Failure::TooLarge)));
        drop(writer);
    }
}
