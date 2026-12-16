//! The installer's only access to the host: files, commands, ports.
//!
//! [`RealSystem`] acts; [`DryRun`] reads and queries through another system
//! but only reports what it would write or run.

use std::fmt;
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::env::Env;
pub use hgl_ai_cap::procs::Identity;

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

/// A command line with optional environment, directory, input and time limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cmd {
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: Option<PathBuf>,
    pub timeout: Option<Duration>,
    pub(crate) deadline: Option<Instant>,
    unattended: bool,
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
            timeout: None,
            deadline: None,
            unattended: false,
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
    /// Close a pipe on stdin (agy treats /dev/null as interactive) and
    /// disable browser helpers for unattended probes.
    pub fn unattended(program: impl Into<String>) -> Self {
        let mut cmd = Self::new(program);
        cmd.unattended = true;
        for &(key, value) in hgl_ai_usage::unattended::ENV {
            cmd = cmd.env(key, value);
        }
        cmd.secret(Vec::new())
    }
    /// Maximum stdout and stderr retained per pipe.
    pub fn bounded_output(mut self, limit: u64) -> Self {
        self.output_limit = limit;
        self
    }
    pub fn timeout(mut self, t: Duration) -> Self {
        self.timeout = Some(t);
        self
    }
    /// Absolute completion limit for a noninteractive helper, including
    /// command setup, both output streams and teardown.
    pub(crate) fn finish_by(mut self, deadline: Instant) -> Self {
        self.deadline = Some(deadline);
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
    pub fn status_text(&self) -> String {
        match (self.code, self.timed_out) {
            (_, true) => "timed out".into(),
            (Some(c), _) => format!("exit {c}"),
            (None, _) => "killed".into(),
        }
    }
    /// The last non-empty line of stderr, else of stdout.
    pub fn detail(&self) -> String {
        let last = |s: &str| {
            s.lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .map(|l| l.trim().to_string())
        };
        last(&self.stderr)
            .or_else(|| last(&self.stdout))
            .unwrap_or_default()
    }
}

/// Holds the macOS client installation lock until dropped.
#[must_use]
pub enum ClientInstallLock {
    Directory(std::fs::File),
    #[cfg(test)]
    Fixture(tokio::sync::OwnedSemaphorePermit),
}

/// Host access. Reads and `query` are side-effect free; everything else changes the host.
pub trait System {
    fn env(&self) -> &Env;
    /// `true` when writes and `run` are only reported.
    fn dry_run(&self) -> bool {
        false
    }
    /// One line of user-facing progress.
    fn say(&self, line: &str);

    fn read(&self, p: &Path) -> io::Result<Vec<u8>>;
    fn read_to_string(&self, p: &Path) -> io::Result<String> {
        String::from_utf8(self.read(p)?).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }
    /// Ask the signed service process for its settled A/B selection.
    fn deployment_slot(
        &self,
        service: crate::service::Service,
        pid: u32,
    ) -> futures::future::LocalBoxFuture<'_, Option<crate::service::Slot>> {
        Box::pin(crate::service::standby::request(service, pid))
    }
    /// Open the current on-disk generation for a Linux A/B handover.
    /// Only a simulated unit manager can have no backing executable.
    fn service_executable(&self) -> io::Result<Option<std::fs::File>> {
        std::fs::File::open(&self.env().exe).map(Some)
    }
    fn exists(&self, p: &Path) -> bool;
    /// The names in directory `p`, sorted; a missing directory has none.
    fn list_dir(&self, p: &Path) -> io::Result<Vec<String>> {
        let entries = match std::fs::read_dir(p) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            entries => entries?,
        };
        let mut names = Vec::new();
        for entry in entries {
            if let Ok(name) = entry?.file_name().into_string() {
                names.push(name);
            }
        }
        names.sort();
        Ok(names)
    }
    /// Permission bits (`0o777` mask).
    fn mode(&self, p: &Path) -> io::Result<u32>;
    /// One path unfollowed: a symlink's target, or owner, group and mode bits.
    fn entry(&self, p: &Path) -> io::Result<hgl_ai_config::builder::Entry> {
        hgl_ai_config::builder::Entry::of(p)
    }
    /// Find an executable on the environment's `PATH`.
    fn which(&self, name: &str) -> Option<PathBuf>;
    /// Find an executable on another `PATH` (another user's).
    fn which_on(&self, path_var: &str, name: &str) -> Option<PathBuf> {
        which_in(path_var, name)
    }
    /// Run a command that changes nothing (status, version, listing).
    fn query(&self, cmd: &Cmd) -> io::Result<Output>;
    /// Send `sig` to the process at `pid` if `accept` takes its identity, through a
    /// handle bound to that one process: a process that gets the pid in between gets
    /// nothing (hgl-ai#407). `None` checks only. `false` when the process is gone, not
    /// readable here, refused, or exits first.
    fn signal_checked(
        &self,
        pid: u32,
        sig: Option<libc::c_int>,
        accept: &dyn Fn(&Identity) -> bool,
    ) -> bool;
    fn port_open(&self, host: &str, port: u16) -> bool;
    /// Whether the hub at `url` accepts the NKey `seed` within a few seconds: the reload
    /// probe of `server user add`, whose key only the newly written `nats.conf` holds.
    fn hub_serves(&self, url: &str, seed: &str) -> bool;
    /// Wait between two looks at the host.
    fn sleep(&self, d: Duration) {
        std::thread::sleep(d);
    }

    /// Write atomically with `mode`, creating parent directories.
    fn write(&self, p: &Path, data: &[u8], mode: u32) -> io::Result<()>;
    fn mkdir(&self, p: &Path) -> io::Result<()>;
    fn chmod(&self, p: &Path, mode: u32) -> io::Result<()>;
    /// Remove a file; absent is fine.
    fn remove_file(&self, p: &Path) -> io::Result<()>;
    /// Remove a directory tree; absent is fine.
    fn remove_dir_all(&self, p: &Path) -> io::Result<()>;
    /// Atomically rename `from` to `to`.
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::rename(from, to)
    }
    /// Copy file `from` to `to` (creating parent directories).
    fn copy_file(&self, from: &Path, to: &Path) -> io::Result<()> {
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(from, to).map(drop)
    }
    /// Hold an exclusive lock on `p` until the returned guard is dropped; `WouldBlock` when
    /// another holder has it. A directory is locked itself (opened read-only, so every path to
    /// it names the same lock); anything else is a file, made when absent.
    fn lock_exclusive(&self, p: &Path) -> io::Result<Box<dyn std::any::Any>> {
        let file = if p.is_dir() {
            std::fs::File::open(p)?
        } else {
            std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(p)?
        };
        file.try_lock().map_err(|e| match e {
            std::fs::TryLockError::WouldBlock => io::Error::from(io::ErrorKind::WouldBlock),
            std::fs::TryLockError::Error(e) => e,
        })?;
        Ok(Box::new(file))
    }
    /// `root/rel` gets `mode` and the owner `uid:gid` on its open descriptor: it must be one
    /// regular file reached through no link (a directory the new owner controls can swap what a
    /// name means, and a pathname `chown` follows the swap).
    fn hand_over_file(
        &self,
        root: &Path,
        rel: &Path,
        mode: u32,
        uid: u32,
        gid: u32,
    ) -> io::Result<()> {
        crate::forge::handoff::hand_over_in(root, rel, mode, uid, gid)
    }
    /// `root/rel` is created (it must not exist), filled with `contents`, given `mode` and the
    /// owner `uid:gid`, all on its open descriptor, reached through no link.
    fn create_secret_file(
        &self,
        root: &Path,
        rel: &Path,
        contents: &[u8],
        mode: u32,
        uid: u32,
        gid: u32,
    ) -> io::Result<()> {
        crate::forge::handoff::create_in(root, rel, contents, mode, uid, gid)
    }
    /// The contents of the one regular file with one name at `root/rel` (at most `max` bytes),
    /// read through its verified descriptor; `None` when absent. A link, a FIFO, a directory or
    /// a second name is an error, never a hang.
    fn read_secret_file(&self, root: &Path, rel: &Path, max: usize) -> io::Result<Option<Vec<u8>>> {
        crate::forge::handoff::read_in(root, rel, max)
    }
    /// Remove the regular file at `root/rel` through its verified parent directory.
    fn remove_secret_file(&self, root: &Path, rel: &Path) -> io::Result<()> {
        crate::forge::handoff::remove_in(root, rel)
    }
    /// Whether `p` itself is there, as an entry: a link counts without being followed, and
    /// absence is `Ok(false)` while anything else that goes wrong is an error.
    fn entry_exists(&self, p: &Path) -> io::Result<bool> {
        match std::fs::symlink_metadata(p) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }
    /// Whether `a` and `b` name one directory entry: once every link is resolved, the same final
    /// name in one directory. A path that follows a file through its atomic replacement (a
    /// spelling with `.` or `..`, a symbolic link, a bind mount, which reaches one directory by
    /// two names) is the same entry; a separate hard link is the same file today and not after
    /// the replacement. An error when either does not exist.
    fn same_entry(&self, a: &Path, b: &Path) -> io::Result<bool> {
        same_entry_by(
            &std::fs::canonicalize(a)?,
            &std::fs::canonicalize(b)?,
            &same_directory,
        )
    }
    /// `p` with every link resolved, as an OS path (no text decoding, no trimming); an error when
    /// it does not exist.
    fn canonicalize(&self, p: &Path) -> io::Result<PathBuf> {
        std::fs::canonicalize(p)
    }
    /// What the link at `p` says, byte for byte; `InvalidInput` when `p` is not a link.
    fn read_link(&self, p: &Path) -> io::Result<PathBuf> {
        std::fs::read_link(p)
    }
    /// Run a command that changes the host.
    fn run(&self, cmd: &Cmd) -> io::Result<Output>;
    /// Transfer an open, locked executable to the D2 install command.
    fn run_reserved(&self, cmd: &Cmd, reservation: std::fs::File) -> io::Result<Output>;
    /// Ask the person at the terminal; `false` without one.
    fn confirm(&self, _question: &str) -> bool {
        false
    }
    /// Ask the person at the terminal for a secret, read without echo; `None` without
    /// a terminal. An empty answer is `Some("")`.
    fn read_secret(&self, _prompt: &str) -> io::Result<Option<String>> {
        Ok(None)
    }
    /// Whether this process may read `p` (a probe; nothing is read).
    fn can_read(&self, p: &Path) -> bool {
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.custom_flags(libc::O_NONBLOCK);
        }
        options.open(p).is_ok()
    }
    /// Same directory inode locked by the macOS multi-user installer script.
    fn macos_client_install_lock(&self) -> io::Result<ClientInstallLock> {
        let directory = std::fs::File::open("/Library/LaunchDaemons")?;
        directory.try_lock()?;
        Ok(ClientInstallLock::Directory(directory))
    }
    /// The numeric owner of `p`.
    fn owner_uid(&self, p: &Path) -> io::Result<u32> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            std::fs::metadata(p).map(|m| m.uid())
        }
        #[cfg(not(unix))]
        {
            let _ = p;
            Ok(0)
        }
    }
}

/// The host itself.
pub struct RealSystem {
    env: Env,
}

impl RealSystem {
    pub fn new(env: Env) -> Self {
        RealSystem { env }
    }
}

impl System for RealSystem {
    fn env(&self) -> &Env {
        &self.env
    }
    fn say(&self, line: &str) {
        println!("{line}");
    }
    fn read(&self, p: &Path) -> io::Result<Vec<u8>> {
        std::fs::read(p)
    }
    fn exists(&self, p: &Path) -> bool {
        p.exists()
    }
    fn mode(&self, p: &Path) -> io::Result<u32> {
        file_mode(p)
    }
    fn which(&self, name: &str) -> Option<PathBuf> {
        which_in(&self.env.path_var, name)
    }
    fn query(&self, cmd: &Cmd) -> io::Result<Output> {
        run_command(cmd)
    }
    fn signal_checked(
        &self,
        pid: u32,
        sig: Option<libc::c_int>,
        accept: &dyn Fn(&Identity) -> bool,
    ) -> bool {
        let Ok(p) = hgl_ai_cap::procs::Process::open(pid) else {
            return false;
        };
        if !p.identity().is_ok_and(|id| accept(&id)) {
            return false;
        }
        sig.is_none_or(|s| p.signal(s).is_ok())
    }
    fn port_open(&self, host: &str, port: u16) -> bool {
        use std::net::{TcpStream, ToSocketAddrs};
        let Ok(addrs) = (host, port).to_socket_addrs() else {
            return false;
        };
        addrs
            .into_iter()
            .any(|a| TcpStream::connect_timeout(&a, Duration::from_secs(1)).is_ok())
    }
    fn hub_serves(&self, url: &str, seed: &str) -> bool {
        probe_hub(url, seed, Duration::from_secs(15))
    }
    fn write(&self, p: &Path, data: &[u8], mode: u32) -> io::Result<()> {
        write_atomic(p, data, mode)
    }
    fn mkdir(&self, p: &Path) -> io::Result<()> {
        std::fs::create_dir_all(p)
    }
    fn chmod(&self, p: &Path, mode: u32) -> io::Result<()> {
        set_mode(p, mode)
    }
    fn remove_file(&self, p: &Path) -> io::Result<()> {
        match std::fs::remove_file(p) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            r => r,
        }
    }
    fn remove_dir_all(&self, p: &Path) -> io::Result<()> {
        match std::fs::remove_dir_all(p) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            r => r,
        }
    }
    fn run(&self, cmd: &Cmd) -> io::Result<Output> {
        run_command(cmd)
    }
    fn run_reserved(&self, cmd: &Cmd, reservation: std::fs::File) -> io::Result<Output> {
        run_reserved(cmd, reservation)
    }
    fn confirm(&self, question: &str) -> bool {
        use std::io::{BufRead as _, IsTerminal as _, Write as _};
        if !std::io::stdin().is_terminal() {
            println!("{question} [y/N] no (no terminal; --print-root-steps prints them)");
            return false;
        }
        print!("{question} [y/N] ");
        let _ = hgl_ai_output::stdout().flush();
        let mut line = String::new();
        let _ = std::io::stdin().lock().read_line(&mut line);
        matches!(line.trim(), "y" | "Y" | "yes")
    }
    fn read_secret(&self, prompt: &str) -> io::Result<Option<String>> {
        tty::read_secret(prompt)
    }
}

/// Reports changes instead of making them; reads and queries go to `inner`.
pub struct DryRun<'a> {
    inner: &'a dyn System,
}

impl<'a> DryRun<'a> {
    pub fn new(inner: &'a dyn System) -> Self {
        DryRun { inner }
    }
}

impl System for DryRun<'_> {
    fn env(&self) -> &Env {
        self.inner.env()
    }
    fn dry_run(&self) -> bool {
        true
    }
    fn say(&self, line: &str) {
        self.inner.say(line)
    }
    fn read(&self, p: &Path) -> io::Result<Vec<u8>> {
        self.inner.read(p)
    }
    fn exists(&self, p: &Path) -> bool {
        self.inner.exists(p)
    }
    fn list_dir(&self, p: &Path) -> io::Result<Vec<String>> {
        self.inner.list_dir(p)
    }
    fn mode(&self, p: &Path) -> io::Result<u32> {
        self.inner.mode(p)
    }
    fn entry(&self, p: &Path) -> io::Result<hgl_ai_config::builder::Entry> {
        self.inner.entry(p)
    }
    fn which(&self, name: &str) -> Option<PathBuf> {
        self.inner.which(name)
    }
    fn which_on(&self, path_var: &str, name: &str) -> Option<PathBuf> {
        self.inner.which_on(path_var, name)
    }
    fn query(&self, cmd: &Cmd) -> io::Result<Output> {
        self.inner.query(cmd)
    }
    fn signal_checked(
        &self,
        pid: u32,
        sig: Option<libc::c_int>,
        accept: &dyn Fn(&Identity) -> bool,
    ) -> bool {
        let ok = self.inner.signal_checked(pid, None, accept);
        if ok && let Some(s) = sig {
            self.say(&format!("would send signal {s} to process {pid}"));
        }
        ok
    }
    fn port_open(&self, host: &str, port: u16) -> bool {
        self.inner.port_open(host, port)
    }
    fn hub_serves(&self, _url: &str, _seed: &str) -> bool {
        self.say("would check that the hub serves the new nats.conf");
        true
    }
    fn write(&self, p: &Path, _data: &[u8], mode: u32) -> io::Result<()> {
        self.say(&format!("would write {} (mode {mode:o})", p.display()));
        Ok(())
    }
    fn mkdir(&self, p: &Path) -> io::Result<()> {
        if !self.inner.exists(p) {
            self.say(&format!("would create {}", p.display()));
        }
        Ok(())
    }
    fn chmod(&self, p: &Path, mode: u32) -> io::Result<()> {
        self.say(&format!("would chmod {mode:o} {}", p.display()));
        Ok(())
    }
    fn remove_file(&self, p: &Path) -> io::Result<()> {
        if self.inner.exists(p) {
            self.say(&format!("would remove {}", p.display()));
        }
        Ok(())
    }
    fn lock_exclusive(&self, _p: &Path) -> io::Result<Box<dyn std::any::Any>> {
        Ok(Box::new(()))
    }
    fn remove_secret_file(&self, root: &Path, rel: &Path) -> io::Result<()> {
        self.say(&format!("would remove {}", root.join(rel).display()));
        Ok(())
    }
    fn create_secret_file(
        &self,
        root: &Path,
        rel: &Path,
        _contents: &[u8],
        mode: u32,
        uid: u32,
        gid: u32,
    ) -> io::Result<()> {
        self.say(&format!(
            "would create {} ({mode:o}, {uid}:{gid})",
            root.join(rel).display()
        ));
        Ok(())
    }
    fn hand_over_file(
        &self,
        root: &Path,
        rel: &Path,
        mode: u32,
        uid: u32,
        gid: u32,
    ) -> io::Result<()> {
        self.say(&format!(
            "would hand over {} ({mode:o}, {uid}:{gid})",
            root.join(rel).display()
        ));
        Ok(())
    }
    fn remove_dir_all(&self, p: &Path) -> io::Result<()> {
        if self.inner.exists(p) {
            self.say(&format!("would remove {}/", p.display()));
        }
        Ok(())
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.say(&format!(
            "would move {} to {}",
            from.display(),
            to.display()
        ));
        Ok(())
    }
    fn copy_file(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.say(&format!(
            "would copy {} to {}",
            from.display(),
            to.display()
        ));
        Ok(())
    }
    fn owner_uid(&self, p: &Path) -> io::Result<u32> {
        self.inner.owner_uid(p)
    }
    fn confirm(&self, question: &str) -> bool {
        self.say(&format!("would ask: {question}"));
        true
    }
    fn read_secret(&self, prompt: &str) -> io::Result<Option<String>> {
        self.say(&format!("would ask: {prompt}"));
        Ok(None)
    }
    fn can_read(&self, p: &Path) -> bool {
        self.inner.can_read(p)
    }
    fn run_reserved(&self, cmd: &Cmd, _: std::fs::File) -> io::Result<Output> {
        self.run(cmd)
    }
    fn run(&self, cmd: &Cmd) -> io::Result<Output> {
        self.say(&format!("would run: {cmd}"));
        Ok(Output::success(""))
    }
}

mod probe_loop {
    use std::future::Future;
    use std::time::Duration;

    /// Retry `attempt` every 250 ms until it succeeds or `wait` expires.
    pub(super) async fn probe_hub<F, Fut>(wait: Duration, mut attempt: F) -> bool
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = bool>,
    {
        let tries = async {
            loop {
                if attempt().await {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        };
        tokio::time::timeout(wait, tries).await.is_ok()
    }
}

/// Wait for the server's permissions-violation event on a probe connection; any
/// disconnect, close or other error ends the round immediately so `probe_hub`
/// retries instead of stalling until the outer deadline (hgl-ai#2014).
async fn await_probe_denial(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<async_nats::Event>,
) -> bool {
    while let Some(event) = rx.recv().await {
        match event {
            async_nats::Event::ServerError(e)
                if e.to_string()
                    .to_lowercase()
                    .contains("permissions violation") =>
            {
                return true;
            }
            async_nats::Event::Disconnected
            | async_nats::Event::Closed
            | async_nats::Event::ServerError(_)
            | async_nats::Event::ClientError(_) => return false,
            _ => {}
        }
    }
    false
}

/// Whether the hub at `url` serves the `nats.conf` that holds the probe key `seed`, by
/// three answers together: a fresh key the file does not hold is refused as an
/// authorization violation (so the endpoint checks keys at all: a hub that admits
/// anonymous clients admits every key); the probe is admitted; and its publish is
/// denied (the probe has no rights). Retried until `wait`, which bounds the whole check,
/// handshakes included. On a thread of its own with its own runtime: callers may already
/// be inside one.
pub fn probe_hub(url: &str, seed: &str, wait: Duration) -> bool {
    let (url, seed) = (url.to_string(), seed.to_string());
    let probe = std::thread::spawn(move || {
        let Ok(rt) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return false;
        };
        rt.block_on(probe_loop::probe_hub(wait, || probe_once(&url, &seed)))
    });
    probe.join().unwrap_or(false)
}

/// One round of [`probe_hub`].
async fn probe_once(url: &str, seed: &str) -> bool {
    let check_stranger = async {
        let Ok(stranger) = nkeys::KeyPair::new_user().seed() else {
            return Err(());
        };
        match async_nats::ConnectOptions::with_nkey(stranger)
            .max_reconnects(0)
            .connect(url)
            .await
        {
            Err(e) if e.kind() == async_nats::ConnectErrorKind::AuthorizationViolation => Ok(()),
            _ => Err(()),
        }
    };
    let check_seed = async {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let Ok(c) = async_nats::ConnectOptions::with_nkey(seed.to_string())
            .max_reconnects(0)
            .event_callback(move |e| {
                let tx = tx.clone();
                async move {
                    let _ = tx.send(e);
                }
            })
            .connect(url)
            .await
        else {
            return Err(());
        };
        if c.publish("hgl.probe", "".into()).await.is_err() || c.flush().await.is_err() {
            return Err(());
        }
        await_probe_denial(&mut rx).await.then_some(()).ok_or(())
    };
    tokio::try_join!(check_stranger, check_seed).is_ok()
}

/// Search a `PATH` value for an executable file.
pub fn which_in(path_var: &str, name: &str) -> Option<PathBuf> {
    if name.contains('/') {
        let p = PathBuf::from(name);
        return is_executable(&p).then_some(p);
    }
    path_var
        .split(':')
        .filter(|d| !d.is_empty())
        .map(|d| Path::new(d).join(name))
        .find(|p| is_executable(p))
}

fn is_executable(p: &Path) -> bool {
    match std::fs::metadata(p) {
        Ok(m) if m.is_file() => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                m.permissions().mode() & 0o111 != 0
            }
            #[cfg(not(unix))]
            {
                true
            }
        }
        _ => false,
    }
}

pub(crate) fn file_mode(p: &Path) -> io::Result<u32> {
    let m = std::fs::metadata(p)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        Ok(m.permissions().mode() & 0o777)
    }
    #[cfg(not(unix))]
    {
        Ok(if m.permissions().readonly() {
            0o444
        } else {
            0o644
        })
    }
}

/// Whether `a` and `b` are one directory: the same device and inode.
pub(crate) fn same_directory(a: &Path, b: &Path) -> io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let (a, b) = (std::fs::metadata(a)?, std::fs::metadata(b)?);
        Ok((a.dev(), a.ino()) == (b.dev(), b.ino()))
    }
    #[cfg(not(unix))]
    {
        Ok(std::fs::canonicalize(a)? == std::fs::canonicalize(b)?)
    }
}

/// Whether two resolved paths are one directory entry: equal, or the same final name in one
/// directory that two paths reach (`same_dir` says so), as a bind mount does.
pub(crate) fn same_entry_by(
    a: &Path,
    b: &Path,
    same_dir: &dyn Fn(&Path, &Path) -> io::Result<bool>,
) -> io::Result<bool> {
    if a == b {
        return Ok(true);
    }
    match (a.file_name(), b.file_name(), a.parent(), b.parent()) {
        (Some(x), Some(y), Some(pa), Some(pb)) if x == y => same_dir(pa, pb),
        _ => Ok(false),
    }
}

fn set_mode(p: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode))
    }
    #[cfg(not(unix))]
    {
        let _ = (p, mode);
        Ok(())
    }
}

/// Write through a temporary file created with `mode`, then rename, so a
/// secret is never readable by others, not even briefly.
pub(crate) fn write_atomic(p: &Path, data: &[u8], mode: u32) -> io::Result<()> {
    if let Some(dir) = p.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let name = p
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = p.with_file_name(format!(".{name}.hgl-ai-tmp"));
    let _ = std::fs::remove_file(&tmp);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(mode);
    }
    let res = (|| {
        let mut f = opts.open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        set_mode(&tmp, mode)?;
        std::fs::rename(&tmp, p)
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// Exercise the native recovery runner in a mapped deploy account.
#[cfg(feature = "integration-tests")]
pub fn run_deadline_fixture(cmd: Cmd, deadline: Instant) -> io::Result<Output> {
    run_command(&cmd.finish_by(deadline))
}

fn run_command(cmd: &Cmd) -> io::Result<Output> {
    let Some(deadline) = cmd.deadline else {
        return exec(cmd, None);
    };
    if Instant::now() >= deadline {
        return Ok(Output::expired());
    }
    // For recovery the caller owns
    // the peer until return, even if the worker is stuck inside spawn or
    // reap. Its close cancels the privileged helper across the sudo boundary.
    #[cfg(target_os = "linux")]
    let (_cancel, input) = {
        let (cancel, socket) = std::os::unix::net::UnixStream::pair()?;
        (
            cancel,
            Some(Stdio::from(std::os::fd::OwnedFd::from(socket))),
        )
    };
    #[cfg(not(target_os = "linux"))]
    let input = None;

    run_until(cmd, input, deadline)
}

fn run_reserved(cmd: &Cmd, reservation: std::fs::File) -> io::Result<Output> {
    let deadline = cmd
        .deadline
        .ok_or_else(|| io::Error::other("missing install deadline"))?;
    // An expired caller cannot infer that sudo or the root helper stopped.
    // The open file description stays locked in every surviving copy.
    run_until(cmd, Some(reservation.into()), deadline)
}

#[cfg(feature = "integration-tests")]
pub fn run_reserved_fixture(
    cmd: Cmd,
    reservation: std::fs::File,
    deadline: Instant,
) -> io::Result<Output> {
    run_reserved(&cmd.finish_by(deadline), reservation)
}

fn run_until(cmd: &Cmd, input: Option<Stdio>, deadline: Instant) -> io::Result<Output> {
    // Neither spawn nor reaping a killed child has a bounded OS wait.
    // Keep ownership with the worker even when the caller must return.
    let (tx, rx) = mpsc::channel();
    let cmd = cmd.clone();
    std::thread::Builder::new().spawn(move || {
        let _ = tx.send(exec(&cmd, input));
    })?;
    match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(result) if Instant::now() < deadline => result,
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            Err(io::Error::other("command worker stopped"))
        }
        _ => Ok(Output::expired()),
    }
}

fn exec(cmd: &Cmd, input: Option<Stdio>) -> io::Result<Output> {
    let mut c = if cmd.unattended {
        hgl_ai_usage::unattended::command(&cmd.program)?
    } else {
        std::process::Command::new(&cmd.program)
    };
    c.args(&cmd.args)
        .stdin(match cmd.input {
            Input::Null => input.unwrap_or_else(Stdio::null),
            Input::Terminal => Stdio::inherit(),
            Input::Secret(_) => Stdio::piped(),
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in &cmd.env {
        c.env(k, v);
    }
    if let Some(d) = &cmd.cwd {
        c.current_dir(d);
    }
    // A command with a time limit gets its own process group, so the limit
    // stops everything it started. Not one that reads the terminal: a background
    // group cannot.
    #[cfg(unix)]
    if !cmd.unattended
        && (cmd.timeout.is_some() || cmd.deadline.is_some())
        && cmd.input != Input::Terminal
    {
        use std::os::unix::process::CommandExt as _;
        c.process_group(0);
    }
    if cmd.deadline.is_some_and(|end| Instant::now() >= end) {
        return Ok(Output::expired());
    }
    let mut child = c.spawn()?;
    if let (Input::Secret(bytes), Some(mut stdin)) = (&cmd.input, child.stdin.take()) {
        let bytes = bytes.clone();
        // A command that exits without reading it all closes the pipe: not an error here.
        std::thread::spawn(move || {
            let _ = stdin.write_all(&bytes);
        });
    }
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
    // For a hard deadline, collect before reaping the group leader. A
    // descendant may retain both pipes after that leader exits. The unreaped
    // leader keeps the process group ID reserved until cancellation.
    let expire = |mut child: std::process::Child| {
        #[cfg(unix)]
        if !cmd.unattended && cmd.input != Input::Terminal {
            // SAFETY: the child leads its own, still reserved group.
            unsafe { libc::killpg(child.id() as libc::pid_t, libc::SIGKILL) };
        }
        let _ = child.kill();
        let _ = child.wait();
        Ok(Output::expired())
    };
    let captured = if let Some(end) = cmd.deadline {
        let read = |rx: &mpsc::Receiver<Vec<u8>>| {
            rx.recv_timeout(end.saturating_duration_since(Instant::now()))
        };
        let Ok(out) = read(&out_rx) else {
            return expire(child);
        };
        let Ok(err) = read(&err_rx) else {
            return expire(child);
        };
        Some((out, err))
    } else {
        None
    };
    let start = Instant::now();
    let status = loop {
        let mut wait = Duration::from_millis(20);
        if let Some(end) = cmd.deadline {
            wait = wait.min(end.saturating_duration_since(Instant::now()));
            if wait.is_zero() {
                return expire(child);
            }
        }
        if let Some(s) = child.try_wait()? {
            break Some(s);
        }
        if cmd.timeout.is_some_and(|t| start.elapsed() >= t) {
            #[cfg(unix)]
            let _ = std::process::Command::new("kill")
                .arg("-KILL")
                .arg(format!("-{}", child.id()))
                .stderr(Stdio::null())
                .status();
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(wait);
    };
    let (out, err) = captured.unwrap_or_else(|| {
        // Ordinary commands keep their existing post-exit pipe grace.
        let grace = if status.is_some() {
            Duration::from_secs(2)
        } else {
            Duration::from_millis(200)
        };
        (
            out_rx.recv_timeout(grace).unwrap_or_default(),
            err_rx.recv_timeout(grace).unwrap_or_default(),
        )
    });
    let stdout_invalid = std::str::from_utf8(&out).is_err();
    let stdout = String::from_utf8_lossy(&out).into_owned();
    let stderr = String::from_utf8_lossy(&err).into_owned();
    Ok(Output {
        code: status.and_then(|s| s.code()),
        timed_out: status.is_none(),
        stdout,
        stdout_invalid,
        stderr,
    })
}

/// The terminal itself, `/dev/tty`: this process's, never one under `sudo`.
#[cfg(unix)]
mod tty {
    use std::io::{self, BufRead as _, Write as _};
    use std::mem::MaybeUninit;
    use std::os::fd::AsRawFd as _;
    use std::sync::atomic::{AtomicI32, Ordering};

    /// The terminal whose settings [`SAVED`] holds, while echo is off; else -1.
    static TTY: AtomicI32 = AtomicI32::new(-1);
    static mut SAVED: MaybeUninit<libc::termios> = MaybeUninit::uninit();
    const SIGNALS: [libc::c_int; 4] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT];

    /// A signal at the prompt: echo back on, then die of it as before.
    extern "C" fn restore_and_reraise(sig: libc::c_int) {
        let fd = TTY.swap(-1, Ordering::SeqCst);
        // SAFETY: async-signal-safe calls only; `SAVED` was written before `TTY` was set.
        unsafe {
            if fd >= 0 {
                libc::tcsetattr(fd, libc::TCSANOW, (&raw const SAVED).cast());
            }
            libc::signal(sig, libc::SIG_DFL);
            libc::raise(sig);
        }
    }

    /// Prompt on the terminal and read one line without echo. `None` without a
    /// terminal. Echo comes back on however the read ends, a signal included.
    pub fn read_secret(prompt: &str) -> io::Result<Option<String>> {
        let Ok(file) = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")
        else {
            return Ok(None);
        };
        let fd = file.as_raw_fd();
        let mut saved = MaybeUninit::<libc::termios>::uninit();
        // SAFETY: `fd` is open; tcgetattr fills `saved` on success.
        if unsafe { libc::tcgetattr(fd, saved.as_mut_ptr()) } != 0 {
            return Ok(None);
        }
        // SAFETY: initialised by tcgetattr above.
        let saved = unsafe { saved.assume_init() };
        let mut quiet = saved;
        quiet.c_lflag &= !(libc::ECHO | libc::ECHOE | libc::ECHOK);
        quiet.c_lflag |= libc::ECHONL;
        let mut old: [MaybeUninit<libc::sigaction>; SIGNALS.len()] =
            [const { MaybeUninit::uninit() }; SIGNALS.len()];
        // SAFETY: one prompt at a time (the installer is single-threaded here); the
        // handler reads `SAVED` only once `TTY` is set, after this write.
        unsafe {
            (&raw mut SAVED).write(MaybeUninit::new(saved));
            TTY.store(fd, Ordering::SeqCst);
            let mut act: libc::sigaction = std::mem::zeroed();
            act.sa_sigaction = restore_and_reraise as *const () as libc::sighandler_t;
            libc::sigemptyset(&mut act.sa_mask);
            for (sig, o) in SIGNALS.iter().zip(old.iter_mut()) {
                libc::sigaction(*sig, &act, o.as_mut_ptr());
            }
        }
        let read = (|| {
            // Echo off before the prompt shows: what is typed after it is never shown.
            // SAFETY: `fd` is open and `quiet` a valid copy of its settings.
            if unsafe { libc::tcsetattr(fd, libc::TCSAFLUSH, &quiet) } != 0 {
                return Err(io::Error::last_os_error());
            }
            let mut w = &file;
            w.write_all(prompt.as_bytes())?;
            w.flush()?;
            let mut line = String::new();
            io::BufReader::new(&file).read_line(&mut line)?;
            Ok(line)
        })();
        // SAFETY: restores what was saved; the old handlers were filled by sigaction.
        unsafe {
            if TTY.swap(-1, Ordering::SeqCst) >= 0 {
                libc::tcsetattr(fd, libc::TCSANOW, &saved);
            }
            for (sig, o) in SIGNALS.iter().zip(old.iter()) {
                libc::sigaction(*sig, o.as_ptr(), std::ptr::null_mut());
            }
        }
        let line = read?;
        Ok(Some(line.trim_end_matches(['\n', '\r']).to_string()))
    }
}

#[cfg(not(unix))]
mod tty {
    pub fn read_secret(_prompt: &str) -> std::io::Result<Option<String>> {
        Ok(None)
    }
}

/// A test system: real files, but only under a temporary root; commands are
/// recorded and answered by a closure.
#[cfg(test)]
pub(crate) mod fake {
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    use super::*;
    use crate::env::Os;

    /// Match the physical paths used by file identity checks and installer walks,
    /// even when the system temporary directory has a symlinked ancestor.
    pub fn canonical_tempdir() -> tempfile::TempDir {
        tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap()
    }

    pub fn dscl_user(name: &str) -> String {
        format!("/Users/{name}")
    }

    pub fn env(home: &Path, os: Os) -> Env {
        Env {
            install: hgl_ai_config::install::InstallProfile::legacy().clone(),
            probe_credentials: hgl_ai_usage::auth::ProbeCredentials::new(Some(home), |_| None),
            home: home.to_path_buf(),
            config_path: home.join(".config/hgl-ai/config.toml"),
            credential_override: None,
            account_paths: Default::default(),
            path_var: "/usr/local/bin:/usr/bin:/bin".into(),
            os,
            arch: "x86_64".into(),
            exe: home.join(".cargo/bin/hgl-ai"),
            in_tmux: false,
            runtime_root: None,
        }
    }

    type Responder = Box<dyn Fn(&Cmd) -> Output>;

    pub struct Fake {
        pub env: Env,
        pub root: PathBuf,
        install_lock: std::sync::Arc<tokio::sync::Semaphore>,
        pub tools: RefCell<BTreeMap<String, PathBuf>>,
        /// Every command, with `true` for `run` and `false` for `query`.
        pub cmds: RefCell<Vec<(bool, Cmd)>>,
        pub said: RefCell<Vec<String>>,
        pub respond: RefCell<Responder>,
        /// The paths `lock_exclusive` holds, in memory: a real lock is shared by a forked child
        /// of any other test until it execs, and would fail a sequential second holder now and then.
        pub held_locks: std::rc::Rc<RefCell<std::collections::BTreeSet<PathBuf>>>,
        pub ports_open: std::cell::Cell<bool>,
        /// When set, only these hosts accept a connection (and only while `ports_open` is true).
        pub only_hosts: RefCell<Option<Vec<String>>>,
        /// Pairs of directories `same_entry` treats as one (a bind mount, which a test cannot make).
        pub same_dirs: RefCell<Vec<(PathBuf, PathBuf)>>,
        /// The answer to every confirmation.
        pub confirms: std::cell::Cell<bool>,
        /// How often [`System::sleep`] was asked for; nothing waits.
        pub slept: std::cell::Cell<u32>,
        /// Run at each [`System::sleep`]: what another process does while this one waits.
        pub on_sleep: RefCell<Option<Box<dyn Fn()>>>,
        /// Paths outside the fake's root that exist (installed system units).
        pub present: std::rc::Rc<RefCell<std::collections::BTreeSet<PathBuf>>>,
        /// Paths outside the fake's root this process may read.
        pub readable: RefCell<std::collections::BTreeSet<PathBuf>>,
        /// The answers to `read_secret`, in order; none left is no terminal.
        pub secrets: RefCell<std::collections::VecDeque<String>>,
        /// Files outside the root at fixed system paths (`/etc/systemd/system/...`), read
        /// by `read` and `exists`.
        pub system_files: RefCell<BTreeMap<PathBuf, String>>,
        /// The answer to `hub_serves` (recorded as the query `probe URL`).
        pub serves: std::cell::Cell<bool>,
        /// `signal_checked`: the running processes. A signal is recorded as the `run`
        /// line `signal SIG PID`.
        pub procs: RefCell<BTreeMap<u32, Identity>>,
    }

    impl Fake {
        /// A fake whose home is `<root>/home`.
        pub fn new(root: &Path, os: Os) -> Fake {
            let home = root.join("home");
            std::fs::create_dir_all(&home).unwrap();
            Fake {
                env: env(&home, os),
                root: root.to_path_buf(),
                install_lock: std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
                tools: RefCell::new(BTreeMap::new()),
                cmds: RefCell::new(Vec::new()),
                said: RefCell::new(Vec::new()),
                respond: RefCell::new(Box::new(|_| Output::success(""))),
                held_locks: Default::default(),
                ports_open: std::cell::Cell::new(true),
                only_hosts: RefCell::new(None),
                same_dirs: RefCell::new(Vec::new()),
                confirms: std::cell::Cell::new(true),
                slept: Default::default(),
                on_sleep: RefCell::new(None),
                present: Default::default(),
                readable: RefCell::new(std::collections::BTreeSet::new()),
                secrets: RefCell::new(std::collections::VecDeque::new()),
                procs: RefCell::new(BTreeMap::new()),
                serves: std::cell::Cell::new(true),
                system_files: RefCell::new(BTreeMap::new()),
            }
        }
        pub fn tool(&self, name: &str) -> PathBuf {
            self.tool_at(name, Path::new("/usr/bin"))
        }
        /// `name` found in `dir`.
        pub fn tool_at(&self, name: &str, dir: &Path) -> PathBuf {
            let p = dir.join(name);
            self.tools.borrow_mut().insert(name.into(), p.clone());
            p
        }
        pub fn on(&self, f: impl Fn(&Cmd) -> Output + 'static) {
            *self.respond.borrow_mut() = Box::new(f);
        }
        /// `query` command lines, in order.
        pub fn queries(&self) -> Vec<String> {
            self.cmds
                .borrow()
                .iter()
                .filter(|(m, _)| !*m)
                .map(|(_, c)| c.line())
                .collect()
        }
        /// `run` command lines, in order.
        pub fn runs(&self) -> Vec<String> {
            self.cmds
                .borrow()
                .iter()
                .filter(|(m, _)| *m)
                .map(|(_, c)| c.line())
                .collect()
        }
        pub fn output(&self) -> String {
            self.said.borrow().join("\n")
        }
        fn guard(&self, p: &Path) {
            assert!(
                p.starts_with(&self.root),
                "fake system touched {} outside {}",
                p.display(),
                self.root.display()
            );
        }
    }

    impl System for Fake {
        fn macos_client_install_lock(&self) -> io::Result<ClientInstallLock> {
            let permit = self
                .install_lock
                .clone()
                .try_acquire_owned()
                .map_err(|_| io::Error::from(io::ErrorKind::WouldBlock))?;
            Ok(ClientInstallLock::Fixture(permit))
        }
        fn env(&self) -> &Env {
            &self.env
        }
        fn say(&self, line: &str) {
            self.said.borrow_mut().push(line.to_string());
        }
        fn read(&self, p: &Path) -> io::Result<Vec<u8>> {
            if let Some(text) = self.system_files.borrow().get(p) {
                return Ok(text.clone().into_bytes());
            }
            self.guard(p);
            std::fs::read(p)
        }
        fn deployment_slot(
            &self,
            service: crate::service::Service,
            _: u32,
        ) -> futures::future::LocalBoxFuture<'_, Option<crate::service::Slot>> {
            Box::pin(std::future::ready(crate::service::standby::settled(
                self, service,
            )))
        }
        fn service_executable(&self) -> io::Result<Option<std::fs::File>> {
            let path = &self.env.exe;
            (path.starts_with(&self.root) && path.is_file())
                .then(|| std::fs::File::open(path))
                .transpose()
        }
        fn exists(&self, p: &Path) -> bool {
            self.system_files.borrow().contains_key(p)
                || self.present.borrow().contains(p)
                || p.starts_with(&self.root) && p.exists()
        }
        fn mode(&self, p: &Path) -> io::Result<u32> {
            self.guard(p);
            file_mode(p)
        }
        /// Outside the fake root, a root-owned 0755 directory: the host's own `/`, `/tmp`.
        fn entry(&self, p: &Path) -> io::Result<hgl_ai_config::builder::Entry> {
            if !p.starts_with(&self.root) {
                return Ok(hgl_ai_config::builder::Entry::Dir(
                    hgl_ai_config::builder::Stat {
                        uid: 0,
                        gid: 0,
                        mode: 0o755,
                    },
                ));
            }
            hgl_ai_config::builder::Entry::of(p)
        }
        fn which(&self, name: &str) -> Option<PathBuf> {
            self.which_on(&self.env.path_var, name)
        }
        fn which_on(&self, path_var: &str, name: &str) -> Option<PathBuf> {
            self.tools.borrow().get(name).cloned().filter(|p| {
                path_var
                    .split(':')
                    .any(|d| !d.is_empty() && p.parent() == Some(Path::new(d)))
            })
        }
        fn query(&self, cmd: &Cmd) -> io::Result<Output> {
            self.cmds.borrow_mut().push((false, cmd.clone()));
            Ok((self.respond.borrow())(cmd))
        }
        fn signal_checked(
            &self,
            pid: u32,
            sig: Option<libc::c_int>,
            accept: &dyn Fn(&Identity) -> bool,
        ) -> bool {
            let Some(id) = self.procs.borrow().get(&pid).cloned() else {
                return false;
            };
            if !accept(&id) {
                return false;
            }
            if let Some(s) = sig {
                let line = Cmd::new("signal").args([s.to_string(), pid.to_string()]);
                self.cmds.borrow_mut().push((true, line));
            }
            true
        }
        fn port_open(&self, host: &str, _port: u16) -> bool {
            self.ports_open.get()
                && self
                    .only_hosts
                    .borrow()
                    .as_ref()
                    .is_none_or(|hosts| hosts.iter().any(|h| h == host))
        }
        fn same_entry(&self, a: &Path, b: &Path) -> io::Result<bool> {
            same_entry_by(
                &std::fs::canonicalize(a)?,
                &std::fs::canonicalize(b)?,
                &|p, q| {
                    let said = self
                        .same_dirs
                        .borrow()
                        .iter()
                        .any(|(x, y)| (x == p && y == q) || (x == q && y == p));
                    if said { Ok(true) } else { same_directory(p, q) }
                },
            )
        }
        fn hub_serves(&self, url: &str, _seed: &str) -> bool {
            self.cmds
                .borrow_mut()
                .push((false, Cmd::new("probe").arg(url)));
            self.serves.get()
        }
        fn sleep(&self, _d: Duration) {
            self.slept.set(self.slept.get() + 1);
            if let Some(f) = self.on_sleep.borrow().as_ref() {
                f();
            }
        }
        fn write(&self, p: &Path, data: &[u8], mode: u32) -> io::Result<()> {
            self.guard(p);
            write_atomic(p, data, mode)
        }
        fn mkdir(&self, p: &Path) -> io::Result<()> {
            self.guard(p);
            std::fs::create_dir_all(p)
        }
        fn chmod(&self, p: &Path, mode: u32) -> io::Result<()> {
            self.guard(p);
            set_mode(p, mode)
        }
        fn canonicalize(&self, p: &Path) -> io::Result<PathBuf> {
            let cmd = Cmd::new("readlink").args(["-f".to_string(), p.display().to_string()]);
            let out = (self.respond.borrow())(&cmd);
            // Only the line's own newline is dropped: a name may end in a space.
            let text = out.stdout.strip_suffix('\n').unwrap_or(&out.stdout);
            if !out.ok() || text.is_empty() {
                return Err(io::Error::from(io::ErrorKind::NotFound));
            }
            Ok(PathBuf::from(text))
        }
        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
            self.guard(from);
            self.guard(to);
            if let Some(parent) = to.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::rename(from, to)
        }
        fn copy_file(&self, from: &Path, to: &Path) -> io::Result<()> {
            self.guard(from);
            self.guard(to);
            if let Some(parent) = to.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::copy(from, to).map(drop)
        }
        fn create_secret_file(
            &self,
            root: &Path,
            rel: &Path,
            contents: &[u8],
            mode: u32,
            uid: u32,
            gid: u32,
        ) -> io::Result<()> {
            let p = root.join(rel);
            self.guard(&p);
            let cmd = Cmd::new("create-secret").args([
                p.display().to_string(),
                format!("{mode:o}"),
                format!("{uid}:{gid}"),
            ]);
            self.cmds.borrow_mut().push((true, cmd.clone()));
            let out = (self.respond.borrow())(&cmd);
            if !out.ok() {
                return Err(io::Error::other(out.detail()));
            }
            // The create is exclusive: a name that exists (a link, a file) is never reused.
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&p)?;
            io::Write::write_all(&mut f, contents)?;
            set_mode(&p, mode)
        }
        fn lock_exclusive(&self, p: &Path) -> io::Result<Box<dyn std::any::Any>> {
            self.guard(p);
            struct Held(
                std::rc::Rc<RefCell<std::collections::BTreeSet<PathBuf>>>,
                PathBuf,
            );
            impl Drop for Held {
                fn drop(&mut self) {
                    self.0.borrow_mut().remove(&self.1);
                }
            }
            if !self.held_locks.borrow_mut().insert(p.to_path_buf()) {
                return Err(io::Error::from(io::ErrorKind::WouldBlock));
            }
            Ok(Box::new(Held(self.held_locks.clone(), p.to_path_buf())))
        }
        fn hand_over_file(
            &self,
            root: &Path,
            rel: &Path,
            mode: u32,
            uid: u32,
            gid: u32,
        ) -> io::Result<()> {
            let p = root.join(rel);
            self.guard(&p);
            let cmd = Cmd::new("handover").args([
                p.display().to_string(),
                format!("{mode:o}"),
                format!("{uid}:{gid}"),
            ]);
            self.cmds.borrow_mut().push((true, cmd.clone()));
            let out = (self.respond.borrow())(&cmd);
            if !out.ok() {
                return Err(io::Error::other(out.detail()));
            }
            if !std::fs::symlink_metadata(&p)?.file_type().is_file() {
                return Err(io::Error::from(io::ErrorKind::InvalidInput));
            }
            set_mode(&p, mode)
        }
        fn remove_file(&self, p: &Path) -> io::Result<()> {
            self.guard(p);
            match std::fs::remove_file(p) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                r => r,
            }
        }
        fn remove_dir_all(&self, p: &Path) -> io::Result<()> {
            self.guard(p);
            match std::fs::remove_dir_all(p) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                r => r,
            }
        }
        fn confirm(&self, question: &str) -> bool {
            self.say(&format!("ask: {question}"));
            self.confirms.get()
        }
        fn read_secret(&self, prompt: &str) -> io::Result<Option<String>> {
            self.say(&format!("secret: {prompt}"));
            Ok(self.secrets.borrow_mut().pop_front())
        }
        fn can_read(&self, p: &Path) -> bool {
            if p.starts_with(&self.root) {
                std::fs::File::open(p).is_ok()
            } else {
                self.readable.borrow().contains(p)
            }
        }
        fn run_reserved(&self, cmd: &Cmd, reservation: std::fs::File) -> io::Result<Output> {
            let result = self.run(cmd);
            drop(reservation);
            result
        }
        fn run(&self, cmd: &Cmd) -> io::Result<Output> {
            self.cmds.borrow_mut().push((true, cmd.clone()));
            Ok((self.respond.borrow())(cmd))
        }
    }

    /// Every file under `dir`, relative, sorted.
    pub fn files(dir: &Path) -> Vec<String> {
        fn walk(base: &Path, d: &Path, out: &mut Vec<String>) {
            let Ok(rd) = std::fs::read_dir(d) else { return };
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(base, &p, out);
                } else {
                    out.push(p.strip_prefix(base).unwrap().display().to_string());
                }
            }
        }
        let mut out = Vec::new();
        walk(dir, dir, &mut out);
        out.sort();
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_real_lock_is_exclusive_until_its_holder_lets_go() {
        let dir = tempfile::tempdir().unwrap();
        let sys = RealSystem::new(fake::env(dir.path(), crate::Os::Linux));
        let p = dir.path().join("x.lock");
        let held = sys.lock_exclusive(&p).unwrap();
        assert_eq!(
            sys.lock_exclusive(&p).err().map(|e| e.kind()),
            Some(io::ErrorKind::WouldBlock)
        );
        drop(held);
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
    fn atomic_write_sets_mode() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a/b/secret");
        write_atomic(&p, b"x", 0o600).unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"x");
        #[cfg(unix)]
        assert_eq!(file_mode(&p).unwrap(), 0o600);
        write_atomic(&p, b"y", 0o644).unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"y");
        assert_eq!(
            std::fs::read_dir(p.parent().unwrap()).unwrap().count(),
            1,
            "no temporary left"
        );
    }

    #[cfg(unix)]
    #[test]
    #[cfg(feature = "integration-tests")]
    fn exec_captures_and_times_out() {
        let o =
            run_command(&Cmd::new("sh").args(["-c", "echo out; echo err >&2; exit 3"])).unwrap();
        assert_eq!(
            (o.code, o.stdout.as_str(), o.stderr.as_str()),
            (Some(3), "out\n", "err\n")
        );
        let t = Instant::now();
        let o = run_command(
            &Cmd::new("sh")
                .args(["-c", "sleep 30; echo late"])
                .timeout(Duration::from_millis(100)),
        )
        .unwrap();
        assert!(o.timed_out && !o.ok());
        assert!(
            t.elapsed() < Duration::from_secs(5),
            "the group was killed, not waited for"
        );
    }

    #[cfg(unix)]
    #[test]
    #[cfg(feature = "integration-tests")]
    fn native_deadline_rejects_expired_work_and_captures_quick_results() {
        let dir = tempfile::tempdir().unwrap();
        let sys = RealSystem::new(fake::env(dir.path(), crate::Os::Linux));
        let start = Instant::now();
        let marker = dir.path().join("started");
        let cmd = Cmd::new("touch")
            .arg(marker.display().to_string())
            .finish_by(start);
        assert!(sys.run(&cmd).unwrap().timed_out);
        assert!(!marker.exists());
        let cmd = Cmd::new("sh")
            .args(["-c", "echo status; echo detail >&2"])
            .finish_by(Instant::now() + Duration::from_secs(30));
        let out = sys.run(&cmd).unwrap();
        assert!(out.ok());
        assert_eq!(
            (out.stdout.as_str(), out.stderr.as_str()),
            ("status\n", "detail\n")
        );
    }

    /// A command reads nothing, this process's input, or a secret it is handed.
    #[cfg(unix)]
    #[test]
    #[cfg(feature = "integration-tests")]
    fn exec_input() {
        let cat = Cmd::new("cat");
        assert_eq!(run_command(&cat).unwrap().stdout, "");
        let o = run_command(&cat.clone().secret("s3cret\n")).unwrap();
        assert_eq!((o.code, o.stdout.as_str()), (Some(0), "s3cret\n"));
        let c = cat.clone().secret("s3cret");
        assert!(!format!("{c:?} {c}").contains("s3cret"), "{c:?}");
        // A command that does not read it still ends.
        let o = run_command(&Cmd::new("true").secret(vec![b'x'; 1 << 20])).unwrap();
        assert!(o.ok());
        let o = run_command(
            &Cmd::new("sh")
                .args(["-c", "[ -t 0 ] || echo no"])
                .terminal(),
        )
        .unwrap();
        let tty = std::io::IsTerminal::is_terminal(&std::io::stdin());
        assert_eq!(o.stdout, if tty { "" } else { "no\n" });
    }

    #[test]
    fn dry_run_changes_nothing() {
        let d = tempfile::tempdir().unwrap();
        let f = fake::Fake::new(d.path(), crate::Os::Linux);
        let dry = DryRun::new(&f);
        let p = f.env.home.join("x/y");
        dry.write(&p, b"z", 0o600).unwrap();
        dry.mkdir(&f.env.home.join("dir")).unwrap();
        dry.run(&Cmd::new("systemctl").arg("--user")).unwrap();
        assert!(!p.exists() && !f.env.home.join("dir").exists());
        assert!(f.runs().is_empty());
        assert!(f.output().contains("would run: systemctl --user"));
    }

    /// hgl-ai#2014: a probe connection that drops after flush before delivering the
    /// permissions violation ends its round immediately so `probe_hub` retries instead
    /// of stalling until the outer deadline expires.
    #[tokio::test(start_paused = true)]
    async fn probe_hub_retries_when_the_probe_connection_drops_before_denial() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let attempts = AtomicUsize::new(0);
        let ok = probe_loop::probe_hub(Duration::from_secs(5), || {
            let round = attempts.fetch_add(1, Ordering::AcqRel);
            async move {
                let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
                tx.send(async_nats::Event::Connected).unwrap();
                match round {
                    0 => tx.send(async_nats::Event::Disconnected).unwrap(),
                    1 => tx.send(async_nats::Event::Closed).unwrap(),
                    2 => tx
                        .send(async_nats::Event::ServerError(
                            async_nats::ServerError::AuthorizationViolation,
                        ))
                        .unwrap(),
                    _ => tx
                        .send(async_nats::Event::ServerError(
                            async_nats::ServerError::Other(
                                "Permissions Violation for Publish to \"hgl.probe\"".into(),
                            ),
                        ))
                        .unwrap(),
                }
                await_probe_denial(&mut rx).await
            }
        })
        .await;
        assert!(
            ok,
            "probe_hub must retry after disconnect, close, and non-permission errors"
        );
        assert_eq!(attempts.load(Ordering::Acquire), 4);

        // A connection that never reports a denial (e.g. a hub that permits publishing
        // to `hgl.probe`) does not pass.
        let stalled_attempts = AtomicUsize::new(0);
        let ok = probe_loop::probe_hub(Duration::from_secs(5), || {
            stalled_attempts.fetch_add(1, Ordering::AcqRel);
            async {
                let (_tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
                await_probe_denial(&mut rx).await
            }
        })
        .await;
        assert!(!ok);
        assert_eq!(stalled_attempts.load(Ordering::Acquire), 1);
    }
}
