//! The deadline and reservation part of v2's native command runner.
use std::{
    io::{self, Read as _},
    process::Stdio,
    sync::mpsc,
    time::{Duration, Instant},
};
/// When a command expires.
#[derive(Clone)]
pub enum Expiry {
    At(Instant),
    /// Once a test sets it. Until then nothing expires.
    #[cfg(feature = "integration")]
    Set(std::sync::Arc<std::sync::OnceLock<Instant>>),
}
impl Expiry {
    fn passed(&self) -> bool {
        match self {
            Expiry::At(end) => Instant::now() >= *end,
            #[cfg(feature = "integration")]
            Expiry::Set(end) => end.get().is_some(),
        }
    }
    /// The time of it. One that is still to be set is waited for.
    fn time(&self) -> Instant {
        match self {
            Expiry::At(end) => *end,
            #[cfg(feature = "integration")]
            Expiry::Set(end) => *end.wait(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cmd {
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub(crate) deadline: Option<Instant>,
    output_limit: u64,
    exit_poll: Duration,
    /// Stay in the process group of this process, and end with it.
    in_group: bool,
}

impl Cmd {
    pub fn new(program: impl Into<String>) -> Self {
        Cmd {
            program: program.into(),
            args: Vec::new(),
            env: Vec::new(),
            deadline: None,
            output_limit: u64::MAX,
            exit_poll: crate::limits::Limits::default().exit_poll(),
            in_group: false,
        }
    }
    pub fn arg(mut self, a: impl Into<String>) -> Self {
        self.args.push(a.into());
        self
    }
    pub fn args<I, S>(mut self, it: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.args.extend(it.into_iter().map(Into::into));
        self
    }
    pub fn env(mut self, k: impl Into<String>, v: impl Into<String>) -> Self {
        self.env.push((k.into(), v.into()));
        self
    }
    /// Maximum stdout and stderr retained per pipe.
    pub fn bounded_output(mut self, limit: u64) -> Self {
        self.output_limit = limit;
        self
    }
    /// How often to look whether the child has ended, once its output has.
    pub fn exit_poll(mut self, every: Duration) -> Self {
        self.exit_poll = every;
        self
    }
    /// Absolute completion limit for a noninteractive helper, including
    /// command setup, both output streams and teardown.
    pub fn finish_by(mut self, deadline: Instant) -> Self {
        self.deadline = Some(deadline);
        self
    }
}
/// What a command printed and how it ended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Output {
    /// Exit code; `None` when killed by a signal or the time limit.
    pub code: Option<i32>,
    pub timed_out: bool,
    pub stdout: String,
    /// Stdout was not UTF-8; `stdout` is its lossy representation.
    pub stdout_invalid: bool,
    pub stderr: String,
}

impl Output {
    pub fn ok(&self) -> bool {
        self.code == Some(0)
    }
    fn expired() -> Self {
        Self {
            timed_out: true,
            ..Self::default()
        }
    }
}
/// Exercise the native recovery runner in a mapped deploy account.
#[cfg(feature = "integration")]
pub fn run_deadline_fixture(cmd: Cmd, expiry: Expiry) -> io::Result<Output> {
    run_cancellable(&cmd, expiry)
}

pub(crate) fn run_command(cmd: &Cmd) -> io::Result<Output> {
    let deadline = cmd
        .deadline
        .ok_or_else(|| io::Error::other("missing command deadline"))?;
    run_cancellable(cmd, Expiry::At(deadline))
}

fn run_cancellable(cmd: &Cmd, expiry: Expiry) -> io::Result<Output> {
    if expiry.passed() {
        return Ok(Output::expired());
    }
    // For recovery the caller owns
    // the peer until return, even if the worker is stuck inside spawn or
    // reap. Its close cancels the privileged helper across the sudo boundary.
    #[cfg(unix)]
    let (_cancel, input) = {
        let (cancel, socket) = std::os::unix::net::UnixStream::pair()?;
        (
            cancel,
            Some(Stdio::from(std::os::fd::OwnedFd::from(socket))),
        )
    };
    #[cfg(not(unix))]
    let input = None;

    run_until(cmd, input, expiry)
}

/// A tool of the system, which gets no input. It stays in the group of this process, so
/// that the end of a supervised verb ends it too.
pub(crate) fn run_alone(cmd: &Cmd) -> io::Result<Output> {
    let deadline = cmd
        .deadline
        .ok_or_else(|| io::Error::other("missing command deadline"))?;
    let mut cmd = cmd.clone();
    cmd.in_group = true;
    run_until(&cmd, None, Expiry::At(deadline))
}

#[cfg(feature = "integration")]
pub fn run_alone_fixture(cmd: Cmd, deadline: Instant) -> io::Result<Output> {
    run_alone(&cmd.finish_by(deadline))
}

pub(crate) fn run_reserved(cmd: &Cmd, reservation: std::fs::File) -> io::Result<Output> {
    let deadline = cmd
        .deadline
        .ok_or_else(|| io::Error::other("missing install deadline"))?;
    run_holding(cmd, reservation, Expiry::At(deadline))
}

fn run_holding(cmd: &Cmd, reservation: std::fs::File, expiry: Expiry) -> io::Result<Output> {
    // An expired caller cannot infer that sudo or the root helper stopped.
    // The open file description stays locked in every surviving copy.
    run_until(cmd, Some(reservation.into()), expiry)
}

#[cfg(feature = "integration")]
pub fn run_reserved_fixture(
    cmd: Cmd,
    reservation: std::fs::File,
    expiry: Expiry,
) -> io::Result<Output> {
    run_holding(&cmd, reservation, expiry)
}

/// With a file as its input, and nothing that outlives an expired caller: the whole
/// process group is ended.
pub(crate) fn run_with_input(cmd: &Cmd, input: std::fs::File) -> io::Result<Output> {
    let deadline = cmd
        .deadline
        .ok_or_else(|| io::Error::other("missing command deadline"))?;
    run_until(cmd, Some(input.into()), Expiry::At(deadline))
}

fn run_until(cmd: &Cmd, input: Option<Stdio>, expiry: Expiry) -> io::Result<Output> {
    // Neither spawn nor reaping a killed child has a bounded OS wait.
    // Keep ownership with the worker even when the caller must return.
    let (tx, rx) = mpsc::channel();
    let (cmd, end) = (cmd.clone(), expiry.clone());
    std::thread::Builder::new().spawn(move || {
        let _ = tx.send(exec(&cmd, input, &end));
    })?;
    let deadline = expiry.time();
    match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(result) if Instant::now() < deadline => result,
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            Err(io::Error::other("command worker stopped"))
        }
        _ => Ok(Output::expired()),
    }
}

fn exec(cmd: &Cmd, input: Option<Stdio>, expiry: &Expiry) -> io::Result<Output> {
    let mut c = std::process::Command::new(&cmd.program);
    c.args(&cmd.args)
        .stdin(input.unwrap_or_else(Stdio::null))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in &cmd.env {
        c.env(k, v);
    }
    if !cmd.in_group {
        use std::os::unix::process::CommandExt as _;
        c.process_group(0);
    }
    if expiry.passed() {
        return Ok(Output::expired());
    }
    let mut child = c.spawn()?;
    // Command retains stdin for reuse. Don't keep a second copy of the
    // install reservation while draining pipes or reaping the launcher.
    drop(c);
    let output_limit = cmd.output_limit;
    let reader = |r: Option<Box<dyn io::Read + Send>>| {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(r) = r {
                let _ = r.take(output_limit).read_to_end(&mut buf);
            }
            let _ = tx.send(buf);
        });
        rx
    };
    let out_rx = reader(
        child
            .stdout
            .take()
            .map(|s| Box::new(s) as Box<dyn io::Read + Send>),
    );
    let err_rx = reader(
        child
            .stderr
            .take()
            .map(|s| Box::new(s) as Box<dyn io::Read + Send>),
    );
    // Collect before reaping the group leader. A descendant may retain
    // both pipes after that leader exits. The unreaped leader keeps the process group ID reserved until cancellation.
    let expire = |mut child: std::process::Child| {
        #[cfg(unix)]
        if !cmd.in_group {
            // SAFETY: the child leads its own, still reserved group.
            unsafe { libc::killpg(child.id() as libc::pid_t, libc::SIGKILL) };
        }
        let _ = child.kill();
        let _ = child.wait();
        Ok(Output::expired())
    };
    let end = expiry.time();
    let read = |rx: &mpsc::Receiver<Vec<u8>>| {
        rx.recv_timeout(end.saturating_duration_since(Instant::now()))
    };
    let Ok(out) = read(&out_rx) else {
        return expire(child);
    };
    let Ok(err) = read(&err_rx) else {
        return expire(child);
    };
    let status = loop {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return expire(child);
        }
        if let Some(status) = child.try_wait()? {
            break status;
        }
        std::thread::sleep(cmd.exit_poll.min(left));
    };
    let stdout_invalid = std::str::from_utf8(&out).is_err();
    let stdout = String::from_utf8_lossy(&out).into_owned();
    let stderr = String::from_utf8_lossy(&err).into_owned();
    Ok(Output {
        code: status.code(),
        timed_out: false,
        stdout,
        stdout_invalid,
        stderr,
    })
}
