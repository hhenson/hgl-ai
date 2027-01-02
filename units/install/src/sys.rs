use std::fmt;
use std::path::PathBuf;
use std::time::Duration;
/// What a command reads on its standard input.
#[derive(Clone, Default, PartialEq, Eq)]
pub enum Input {
    /// Nothing: `/dev/null`.
    #[default]
    Null,
    /// This process's own, the terminal: for a step that may prompt (sudo's password).
    Terminal,
    /// These bytes, then end of file. A secret: never shown, not even by `Debug`.
    Secret(Vec<u8>),
}

impl fmt::Debug for Input {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Input::Null => f.write_str("Null"),
            Input::Terminal => f.write_str("Terminal"),
            Input::Secret(b) => write!(f, "Secret(<{} bytes>)", b.len()),
        }
    }
}

/// How long a command may run, unless its caller or [`Within`] sets another limit.
pub const TIME_LIMIT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Limit {
    /// That of the system which runs it.
    Usual,
    Own(Option<Duration>),
}

/// How much of a command's stderr is kept, where its caller asks for it.
const STDERR_KEPT: u64 = 4 << 10;

/// A command line with optional environment, directory and input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cmd {
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: Option<PathBuf>,
    output_limit: u64,
    time_limit: Limit,
    keep_stderr: bool,
    pub input: Input,
}

impl Cmd {
    pub fn new(program: impl Into<String>) -> Self {
        Cmd {
            program: program.into(),
            args: Vec::new(),
            env: Vec::new(),
            cwd: None,
            output_limit: u64::MAX,
            time_limit: Limit::Usual,
            keep_stderr: false,
            input: Input::Null,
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
    pub fn cwd(mut self, d: impl Into<PathBuf>) -> Self {
        self.cwd = Some(d.into());
        self
    }
    /// Keep the start of its stderr, which is else dropped. It is anybody's text: the caller
    /// shows only what it knows.
    pub fn keep_stderr(mut self) -> Self {
        self.keep_stderr = true;
        self
    }
    /// The bytes that it may print on stdout. More is an error.
    pub fn bounded_output(mut self, limit: u64) -> Self {
        self.output_limit = limit;
        self
    }
    /// How long the command may run in place of the usual limit; `None` sets no limit.
    pub fn time_limit(mut self, limit: Option<Duration>) -> Self {
        self.time_limit = Limit::Own(limit);
        self
    }
    /// Its own time limit, if it has one, and the bytes that it may answer.
    #[cfg(test)]
    pub fn limits(&self) -> (Option<Duration>, u64) {
        let own = match self.time_limit {
            Limit::Usual => None,
            Limit::Own(own) => own,
        };
        (own, self.output_limit)
    }
    /// Read this process's terminal (see [`Input::Terminal`]).
    pub fn terminal(mut self) -> Self {
        self.input = Input::Terminal;
        self
    }
    /// Read `secret`, then end of file.
    pub fn secret(mut self, secret: impl Into<Vec<u8>>) -> Self {
        self.input = Input::Secret(secret.into());
        self
    }
    /// Program and arguments.
    pub fn argv(&self) -> Vec<String> {
        std::iter::once(self.program.clone())
            .chain(self.args.iter().cloned())
            .collect()
    }
    /// The program and arguments joined with single spaces (test matching).
    pub fn line(&self) -> String {
        self.argv().join(" ")
    }
}

/// Quote one word for a POSIX shell when it needs it.
pub fn shell_quote(s: &str) -> String {
    let plain = !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./=:,+@%^".contains(c));
    if plain {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

impl fmt::Display for Cmd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let words: Vec<String> = self.argv().iter().map(|w| shell_quote(w)).collect();
        f.write_str(&words.join(" "))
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
    /// Empty unless the command keeps it ([`Cmd::keep_stderr`]).
    pub stderr: String,
}

impl Output {
    pub(crate) fn expired() -> Self {
        Self {
            timed_out: true,
            ..Self::default()
        }
    }
    pub fn success(stdout: impl Into<String>) -> Self {
        Output {
            code: Some(0),
            timed_out: false,
            stdout: stdout.into(),
            stdout_invalid: false,
            stderr: String::new(),
        }
    }
    pub fn failure(code: i32, stderr: impl Into<String>) -> Self {
        Output {
            code: Some(code),
            timed_out: false,
            stdout: String::new(),
            stdout_invalid: false,
            stderr: stderr.into(),
        }
    }
    pub fn ok(&self) -> bool {
        self.code == Some(0)
    }
}
use std::cell::RefCell;
use std::io;
use std::process::{Command, Stdio};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

impl Cmd {
    pub fn command(&self) -> Command {
        let mut c = Command::new(&self.program);
        c.env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .args(&self.args)
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            .stdin(match self.input {
                Input::Null => Stdio::null(),
                Input::Terminal => Stdio::inherit(),
                Input::Secret(_) => Stdio::piped(),
            })
            .stdout(Stdio::piped())
            .stderr(if self.keep_stderr {
                Stdio::piped()
            } else {
                Stdio::null()
            });
        if let Some(d) = &self.cwd {
            c.current_dir(d);
        }
        c
    }
}
pub trait System {
    fn run(&self, cmd: &Cmd) -> io::Result<Output>;
}
impl<S: System + ?Sized> System for &S {
    fn run(&self, cmd: &Cmd) -> io::Result<Output> {
        (**self).run(cmd)
    }
}
pub struct DryRun;
impl System for DryRun {
    fn run(&self, cmd: &Cmd) -> io::Result<Output> {
        report!("would run: {cmd}");
        Ok(Output::success(""))
    }
}
pub struct RealSystem;
impl System for RealSystem {
    fn run(&self, cmd: &Cmd) -> io::Result<Output> {
        // The installer also runs on a current-thread hub runtime. Never
        // nest a runtime there or orphan a blocking pipe reader on timeout.
        std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()?
                        .block_on(run_child(cmd))
                })
                .join()
                .map_err(|_| io::Error::other("command supervisor failed"))?
        })
    }
}

/// Runs commands with a set limit in place of the usual one. One that ends there is an
/// error, which names the setting. `expired` keeps it for a caller that drops errors.
pub struct Within<'a, S: System = RealSystem> {
    pub system: S,
    pub limit: Duration,
    pub setting: &'static str,
    pub expired: Option<&'a RefCell<Vec<String>>>,
}
impl<S: System> System for Within<'_, S> {
    fn run(&self, cmd: &Cmd) -> io::Result<Output> {
        if cmd.time_limit != Limit::Usual {
            return self.system.run(cmd);
        }
        let out = self.system.run(&cmd.clone().time_limit(Some(self.limit)))?;
        if out.timed_out {
            let program = cmd.program.rsplit('/').next().unwrap_or_default();
            let seconds = self.limit.as_secs();
            let why = format!(
                "{program} ran out of time after {seconds} s ({})",
                self.setting
            );
            if let Some(expired) = self.expired {
                expired.borrow_mut().push(why.clone());
            }
            return Err(io::Error::new(io::ErrorKind::TimedOut, why));
        }
        Ok(out)
    }
}

async fn run_child(cmd: &Cmd) -> io::Result<Output> {
    let mut child = tokio::process::Command::from(cmd.command())
        .kill_on_drop(true)
        .spawn()?;
    let mut stdout = child
        .stdout
        .take()
        .unwrap()
        .take(cmd.output_limit.saturating_add(1));
    let input = child.stdin.take();
    let stderr = child.stderr.take();
    let mut bytes = vec![];
    let run = async {
        let write = async {
            if let (Input::Secret(data), Some(mut stdin)) = (&cmd.input, input) {
                let _ = stdin.write_all(data).await;
            }
            Ok::<_, io::Error>(())
        };
        let collect = async {
            stdout.read_to_end(&mut bytes).await?;
            if bytes.len() as u64 > cmd.output_limit {
                return Err(io::Error::other("oversized command output"));
            }
            child.wait().await
        };
        let keep = async {
            let mut said = vec![];
            if let Some(mut pipe) = stderr {
                (&mut pipe).take(STDERR_KEPT).read_to_end(&mut said).await?;
                // Read on, or the command waits for a reader.
                tokio::io::copy(&mut pipe, &mut tokio::io::sink()).await?;
            }
            Ok(said)
        };
        let (status, (), said) = tokio::try_join!(collect, write, keep)?;
        Ok::<_, io::Error>((status, said))
    };
    let limit = match cmd.time_limit {
        Limit::Usual => Some(TIME_LIMIT),
        Limit::Own(limit) => limit,
    };
    let result = match limit {
        Some(limit) => tokio::time::timeout(limit, run).await,
        None => Ok(run.await),
    };
    match result {
        Ok(Ok((status, said))) => Ok(Output {
            code: status.code(),
            stdout_invalid: std::str::from_utf8(&bytes).is_err(),
            stdout: String::from_utf8_lossy(&bytes).into_owned(),
            stderr: String::from_utf8_lossy(&said).into_owned(),
            ..Output::default()
        }),
        other => {
            // `runuser` passes this on to what it started. A kill would leave that running.
            if let Some(pid) = child.id() {
                unsafe { libc::kill(pid as i32, libc::SIGTERM) };
            }
            let grace = hgl_ai_kit::adaptor::proc::Limits::default().kill_grace;
            if tokio::time::timeout(grace, child.wait()).await.is_err() {
                let _ = child.start_kill();
                child.wait().await?;
            }
            match other {
                Ok(Err(e)) => Err(e),
                _ => Ok(Output::expired()),
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dry_run_changes_nothing() {
        assert!(DryRun.run(&Cmd::new("absent-command")).unwrap().ok());
    }
    #[test]
    fn quoting() {
        assert_eq!(shell_quote("abc-1.2/x"), "abc-1.2/x");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
        assert_eq!(shell_quote(""), "''");
        let c = Cmd::new("tmux")
            .args(["new-session", "-s", "hgl-w1"])
            .arg("a b");
        assert_eq!(c.to_string(), "tmux new-session -s hgl-w1 'a b'");
    }
    #[test]
    fn a_command_has_a_minute_unless_its_caller_sets_the_limit() {
        let cmd = Cmd::new("x");
        assert_eq!(cmd.time_limit, Limit::Usual);
        assert_eq!(TIME_LIMIT, Duration::from_secs(60));
        assert_eq!(cmd.time_limit(None).time_limit, Limit::Own(None));
    }
    #[test]
    fn a_set_limit_takes_the_place_of_the_usual_one_and_an_expiry_names_it() {
        struct Slow;
        impl System for Slow {
            fn run(&self, cmd: &Cmd) -> io::Result<Output> {
                match cmd.time_limit {
                    Limit::Own(Some(limit)) => assert_eq!(limit, Duration::from_secs(7)),
                    other => assert_eq!(other, Limit::Own(None)),
                }
                Ok(Output::expired())
            }
        }
        let expired = RefCell::default();
        let system = Within {
            system: Slow,
            limit: Duration::from_secs(7),
            setting: "limits.command_seconds",
            expired: Some(&expired),
        };
        let why = "slow ran out of time after 7 s (limits.command_seconds)";
        let error = system.run(&Cmd::new("/bin/slow")).unwrap_err();
        assert_eq!(error.to_string(), why);
        // A caller's own limit stays, and the caller judges its expiry.
        let own = Cmd::new("own").time_limit(None);
        assert!(system.run(&own).unwrap().timed_out);
        assert_eq!(expired.into_inner(), [why]);
    }
    crate::integration_items!("src_sys_tests.rs");
}

crate::integration_items!("src_sys.rs");
