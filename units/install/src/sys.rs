use std::fmt;
use std::path::PathBuf;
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

/// A command line with optional environment, directory and input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cmd {
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: Option<PathBuf>,
    output_limit: u64,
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
    /// Maximum stdout and stderr retained per pipe.
    pub fn bounded_output(mut self, limit: u64) -> Self {
        self.output_limit = limit;
        self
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
    pub stderr: String,
}

impl Output {
    fn expired() -> Self {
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
use std::io::{self, Read, Write};
use std::process::{Command, Stdio};
use std::time::Duration;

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
            .stderr(Stdio::null());
        if let Some(d) = &self.cwd {
            c.current_dir(d);
        }
        c
    }
}
pub trait System {
    fn run(&self, cmd: &Cmd) -> io::Result<Output>;
}
pub struct DryRun;
impl System for DryRun {
    fn run(&self, cmd: &Cmd) -> io::Result<Output> {
        println!("would run: {cmd}");
        Ok(Output::success(""))
    }
}
pub struct RealSystem;
impl System for RealSystem {
    fn run(&self, cmd: &Cmd) -> io::Result<Output> {
        let mut child = cmd.command().spawn()?;
        if let (Input::Secret(bytes), Some(mut stdin)) = (&cmd.input, child.stdin.take()) {
            let bytes = bytes.clone();
            std::thread::spawn(move || {
                let _ = stdin.write_all(&bytes);
            });
        }
        let mut stdout = child.stdout.take().unwrap();
        let limit = cmd.output_limit;
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut bytes = vec![];
            let result = stdout
                .by_ref()
                .take(limit.saturating_add(1))
                .read_to_end(&mut bytes);
            let _ = tx.send(result.map(|_| bytes));
        });
        let Ok(out) = rx.recv_timeout(Duration::from_secs(60)) else {
            let _ = child.kill();
            child.wait()?;
            return Ok(Output::expired());
        };
        let out = out?;
        if out.len() as u64 > limit {
            let _ = child.kill();
            child.wait()?;
            return Err(io::Error::other("oversized command output"));
        }
        Ok(Output {
            code: child.wait()?.code(),
            stdout_invalid: std::str::from_utf8(&out).is_err(),
            stdout: String::from_utf8_lossy(&out).into_owned(),
            ..Output::default()
        })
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
    #[cfg(feature = "integration")]
    #[test]
    fn exec_input() {
        let cat = Cmd::new("cat");
        assert_eq!(RealSystem.run(&cat).unwrap().stdout, "");
        let o = RealSystem.run(&cat.clone().secret("s3cret\n")).unwrap();
        assert_eq!((o.code, o.stdout.as_str()), (Some(0), "s3cret\n"));
        let c = cat.clone().secret("s3cret");
        assert!(!format!("{c:?} {c}").contains("s3cret"), "{c:?}");
        // A command that does not read it still ends.
        let o = RealSystem
            .run(&Cmd::new("true").secret(vec![b'x'; 1 << 20]))
            .unwrap();
        assert!(o.ok());
        let o = RealSystem
            .run(
                &Cmd::new("sh")
                    .args(["-c", "[ -t 0 ] || echo no"])
                    .terminal(),
            )
            .unwrap();
        let tty = std::io::IsTerminal::is_terminal(&std::io::stdin());
        assert_eq!(o.stdout, if tty { "" } else { "no\n" });
    }
}
