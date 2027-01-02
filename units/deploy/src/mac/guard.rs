//! The parent of deploy's own agent on a Mac. launchd has no `ExecStopPost`, so this does
//! what that of install's service does on Linux: if a new agent does not start, it puts the
//! version before back. It is the root-owned copy of the helper, which no roll replaces, but
//! it runs as the deploy login and has no other right than the agent's grant.
use super::files;
use crate::local::{Helper, Inspection, Local};
use crate::upgrade::{BinaryId, EXIT_RESTART};
use anyhow::{Context as _, Result, ensure};
use std::path::{Path, PathBuf};
use std::process::{ExitCode, Stdio};
use std::time::Duration;
use tokio::io::AsyncReadExt as _;
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use tokio::signal::unix::{SignalKind, signal};

/// Set for the agent: its standard input is a socket that takes one byte once it is ready.
const GUARDED: &str = "HGL_AI_DEPLOY_GUARD";
/// For the agent to be ready, as `agent_start_seconds` of install.
pub(crate) const START: Duration = Duration::from_secs(300);

/// The agent does its work from here on. Nothing happens without a guard.
pub(crate) fn tell_ready() {
    use std::io::Write as _;
    use std::os::fd::FromRawFd as _;
    if std::env::var_os(GUARDED).is_none() {
        return;
    }
    // SAFETY: the guard gave this descriptor, and it is not closed here.
    let input = unsafe { std::fs::File::from_raw_fd(0) };
    if let Err(e) = std::mem::ManuallyDrop::new(input).write_all(b".") {
        tracing::warn!(error = %e, "cannot tell the guard that the agent is ready");
    }
}

pub(super) fn main(marker: &Path) -> ExitCode {
    match guard(marker) {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("deploy guard: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn guard(marker: &Path) -> Result<u8> {
    // SAFETY: the call has no condition.
    ensure!(unsafe { libc::geteuid() } != 0, "the guard is not for root");
    let marker = files::absolute(marker.to_str().context("invalid path")?)?;
    let helper = std::env::current_exe()?;
    let profile = files::text(&helper.with_file_name("profile"))?;
    let line = profile.lines().find_map(|l| l.strip_prefix("binary "));
    let program = files::absolute(line.context("incomplete profile")?)?;
    let local = Local {
        helper,
        stage: PathBuf::new(),
        binary: program.clone(),
        artifact: String::new(),
        service: false,
        host_file: PathBuf::new(),
        live: Default::default(),
        system: crate::local::host(),
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let mut told = signal(SignalKind::terminate())?;
        let stop = async move {
            told.recv().await;
        };
        let mut agent = Command::new(&program);
        agent.arg("agent");
        let late = tokio::time::sleep(START);
        run(agent, &program, &marker, &local, late, stop).await
    })
}

/// Run the agent to its end, and put the version before back if it failed. Its exit status:
/// launchd starts the guard again after a failure, so an agent that ends before it is ready
/// always counts as one. `late` is the end of its time to become ready.
pub async fn run(
    agent: Command,
    program: &Path,
    marker: &Path,
    helper: &dyn Helper,
    late: impl Future<Output = ()>,
    stop: impl Future<Output = ()>,
) -> Result<u8> {
    let began = BinaryId::of(program).ok();
    let code = match watch(agent, late, stop).await {
        Ok(End::Stopped(code)) => return Ok(code),
        Ok(End::Ready(code)) if code == 0 || i32::from(code) == EXIT_RESTART => return Ok(code),
        Ok(End::Ready(code)) => code,
        Ok(End::Early(code)) => code.max(1),
        Ok(End::Hung) => {
            eprintln!("deploy guard: the agent was not ready in time");
            1
        }
        // It does not even start.
        Err(e) => {
            eprintln!("deploy guard: {e:#}");
            1
        }
    };
    if put_back(program, began, marker, helper).await? {
        eprintln!("deploy guard: put the version before back");
    }
    Ok(code)
}

enum End {
    /// By a signal of launchd.
    Stopped(u8),
    /// By itself, once it was ready.
    Ready(u8),
    /// By itself, before that.
    Early(u8),
    Hung,
}

async fn watch(
    mut agent: Command,
    late: impl Future<Output = ()>,
    stop: impl Future<Output = ()>,
) -> Result<End> {
    let (ours, theirs) = std::os::unix::net::UnixStream::pair()?;
    ours.set_nonblocking(true)?;
    let mut last = ours.try_clone()?;
    let mut ours = UnixStream::from_std(ours)?;
    agent
        .env(GUARDED, "1")
        .stdin(Stdio::from(std::os::fd::OwnedFd::from(theirs)))
        .kill_on_drop(true);
    let mut child = agent.spawn().context("the agent does not start")?;
    // It keeps a copy of the socket.
    drop(agent);
    let mut stop = std::pin::pin!(stop);
    let ready = async {
        if ours.read_u8().await.is_err() {
            // Closed with no notice: its end or the limit decides.
            std::future::pending::<()>().await;
        }
    };
    tokio::select! {
        biased;
        code = ended(&mut child) => {
            let code = code?;
            // The notice can have come with the end.
            let told = std::io::Read::read(&mut last, &mut [0]).is_ok_and(|n| n == 1);
            return Ok(if told { End::Ready(code) } else { End::Early(code) });
        }
        () = &mut stop => return stopped(&mut child).await,
        () = ready => {}
        () = late => {
            child.kill().await?;
            return Ok(End::Hung);
        }
    }
    tokio::select! {
        biased;
        code = ended(&mut child) => Ok(End::Ready(code?)),
        () = &mut stop => stopped(&mut child).await,
    }
}

async fn ended(child: &mut Child) -> Result<u8> {
    let code = child.wait().await?.code();
    Ok(code.and_then(|code| u8::try_from(code).ok()).unwrap_or(1))
}

/// launchd told only the guard. It ends both once `ExitTimeOut` is over.
async fn stopped(child: &mut Child) -> Result<End> {
    if let Some(pid) = child.id() {
        // SAFETY: the child is not reaped, so the ID is its own.
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
    }
    Ok(End::Stopped(ended(child).await?))
}

/// The rules of `back` in `units/install/src/pair.rs`: the agent was about to roll to the
/// version that the helper has now, and the failed run began with the program that is
/// installed now. An old agent that fails after the install says nothing of the new one.
async fn put_back(
    program: &Path,
    began: Option<BinaryId>,
    marker: &Path,
    helper: &dyn Helper,
) -> Result<bool> {
    let Ok(rolling) = std::fs::read_to_string(marker) else {
        return Ok(false);
    };
    if began.is_some() && BinaryId::of(program).ok() != began {
        return Ok(false);
    }
    let has = match helper.inspect().await? {
        Inspection::Complete { installed, .. } => installed,
        Inspection::Incomplete { candidate, .. } => candidate,
    };
    if rolling.trim_end() != has.stamp() {
        return Ok(false);
    }
    helper.rollback().await?;
    Ok(true)
}
