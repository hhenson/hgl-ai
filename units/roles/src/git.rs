//! A thin runner over the `git` command line (docs/design.md §1: no git library).

use std::ffi::{OsStr, OsString};
use std::io::{BufRead, BufReader, Read};
use std::os::{fd::AsRawFd as _, unix::process::CommandExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use crate::{
    Env, Result, TreeError,
    child::{Prefix, Stop},
    limits::{FORGE_ANSWER, GIT_BUSY_TRIES, Limits, Wait},
};

/// How to run `git`: the program and extra environment (tests isolate the user's config).
#[derive(Debug, Clone)]
pub struct Git {
    #[cfg(test)]
    pub(crate) script: Option<crate::scripted::Script>,
    pub program: PathBuf,
    pub env: Vec<(OsString, OsString)>,
    /// Names the host file with the settings.
    pub(crate) host: Stop,
    pub(crate) follow_claim: Option<Arc<std::fs::File>>,
}

/// Whether a program that was busy once more is started again.
fn try_again(tries: &mut u64, host: &Stop) -> bool {
    *tries += 1;
    *tries < Limits::read(&host.env).count(&GIT_BUSY_TRIES)
}

impl Default for Git {
    fn default() -> Self {
        Git {
            #[cfg(test)]
            script: None,
            program: PathBuf::from("git"),
            env: Vec::new(),
            host: Stop::new(&Env::new()),
            follow_claim: None,
        }
    }
}

/// What a finished `git` command printed.
#[derive(Debug, Clone)]
pub struct Out {
    pub ok: bool,
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl From<std::process::Output> for Out {
    fn from(out: std::process::Output) -> Self {
        Out {
            ok: out.status.success(),
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }
    }
}

impl Git {
    /// A runner that ignores the user's and the system's git configuration.
    pub fn isolated(global_config: &Path) -> Self {
        Git {
            #[cfg(test)]
            script: None,
            program: PathBuf::from("git"),
            env: vec![
                (
                    "GIT_CONFIG_GLOBAL".into(),
                    global_config.as_os_str().to_owned(),
                ),
                ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
            ],
            host: Stop::new(&Env::new()),
            follow_claim: None,
        }
    }

    /// Run and return the outcome whatever the exit status.
    pub fn output<I, S>(&self, cwd: &Path, args: I) -> Result<Out>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.output_env(cwd, args, &[])
    }

    /// [`Git::output`] with extra environment (`GIT_INDEX_FILE`, ...).
    pub fn output_env<I, S>(&self, cwd: &Path, args: I, env: &[(&str, &OsStr)]) -> Result<Out>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        Ok(Out::from(self.raw_output_env(cwd, args, env)?))
    }

    fn raw_output_env<I, S>(
        &self,
        cwd: &Path,
        args: I,
        env: &[(&str, &OsStr)],
    ) -> Result<std::process::Output>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let args: Vec<OsString> = args.into_iter().map(|a| a.as_ref().to_owned()).collect();
        #[cfg(test)]
        if let Some(script) = &self.script {
            return Ok(script.next(&args));
        }
        self.when_free(|| self.command(cwd, &args, env).output())
    }

    /// Give what a command prints to `read` as it comes: it can be more than the memory
    /// holds. An error where the command fails, whatever `read` made of it.
    pub(crate) fn read_env<T>(
        &self,
        cwd: &Path,
        args: &[OsString],
        env: &[(&str, &OsStr)],
        read: impl FnOnce(&mut dyn BufRead) -> std::io::Result<T>,
    ) -> Result<T> {
        let io = |e| TreeError::io(&self.program, e);
        let ended = |status: std::process::ExitStatus, stderr: &[u8]| {
            if status.success() {
                return Ok(());
            }
            let stderr = String::from_utf8_lossy(stderr);
            Err(failed(args, status.code(), &stderr))
        };
        #[cfg(test)]
        if let Some(script) = &self.script {
            let out = script.next(args);
            let value = read(&mut out.stdout.as_slice()).map_err(io)?;
            return ended(out.status, &out.stderr).map(|()| value);
        }
        let mut child = self.when_free(|| {
            self.command(cwd, args, env)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
        })?;
        let mut stdout = BufReader::new(child.stdout.take().expect("piped above"));
        let mut stderr = child.stderr.take().expect("piped above");
        // Both at once: a command that fills the one waits, and does not end the other.
        let (value, told) = std::thread::scope(|scope| {
            let told = scope.spawn(move || {
                let mut told = vec![];
                stderr.read_to_end(&mut told).map(|_| told)
            });
            let value = read(&mut stdout);
            // Closed before the wait: a command that still prints ends.
            drop(stdout);
            (value, told.join().expect("the reader of stderr"))
        });
        let status = child.wait().map_err(io)?;
        let value = value.map_err(io)?;
        ended(status, &told.map_err(io)?).map(|()| value)
    }

    /// Start a command, again where its program was busy.
    fn when_free<T>(&self, start: impl Fn() -> std::io::Result<T>) -> Result<T> {
        // A program exec'd while it is open for writing fails with ETXTBSY before it
        // runs (hgl-ai#1083: on a busy build host a just-written test `git` wrapper is
        // opened for writing again by another process between its write and its first
        // exec). Nothing ran, so retrying is side-effect-free; a program that stays
        // busy fails as before. No sleep: the failed spawn and a yield are the pacing.
        let mut tries = 0;
        loop {
            match start() {
                Ok(out) => return Ok(out),
                Err(e)
                    if e.kind() == std::io::ErrorKind::ExecutableFileBusy
                        && try_again(&mut tries, &self.host) =>
                {
                    std::thread::yield_now();
                }
                Err(e) => return Err(TreeError::io(&self.program, e)),
            }
        }
    }

    fn command(&self, cwd: &Path, args: &[OsString], env: &[(&str, &OsStr)]) -> Command {
        let mut cmd = Command::new(&self.program);
        cmd.args(args)
            .current_dir(cwd)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_COMMON_DIR")
            // The bridge's own endpoint is for the role alone.
            .env_remove(crate::endpoint::ENDPOINT_ENV)
            .env_remove(crate::endpoint::TOKEN_ENV)
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            .envs(env.iter().map(|(k, v)| (k, v)))
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("LC_ALL", "C")
            .stdin(Stdio::null());
        if let Some(claim) = &self.follow_claim {
            let fd = claim.as_raw_fd();
            // SAFETY: the claim stays open in self through spawn. Clear
            // close-on-exec in the child only, so a surviving push fences
            // follow-check even if the role that started it was killed.
            unsafe {
                cmd.pre_exec(move || {
                    if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        cmd
    }

    /// [`Git::output_env`] for a command that `stop` or its `limit` ends, as one that reaches
    /// the forge, which can accept a connection and never answer. An error where it was
    /// ended: its outcome is unknown. Reading only a prefix can close the pipe early.
    async fn stoppable_env(
        &self,
        cwd: &Path,
        args: &[OsString],
        env: &[(&str, &OsStr)],
        stop: &Stop,
        limit: Option<&Wait>,
        prefix: Option<Prefix<'_>>,
    ) -> Result<std::process::Output> {
        #[cfg(test)]
        if let Some(script) = &self.script {
            if script.silent(args) {
                let why = crate::child::over(stop, limit).await;
                return Err(failed(args, None, &why));
            }
            let mut out = script.next(args);
            if let Some(prefix) = prefix {
                out.stdout = prefix
                    .read(out.stdout.as_slice())
                    .await
                    .map_err(|e| TreeError::io(&self.program, e))?;
            }
            return Ok(out);
        }
        // Busy as in `raw_output_env`.
        let mut tries = 0;
        loop {
            let mut cmd = self.command(cwd, args, env).into();
            let ran = match prefix {
                Some(prefix) => crate::child::first(&mut cmd, stop, limit, prefix).await,
                None => crate::child::output(&mut cmd, stop, limit).await,
            };
            match ran {
                Ok(Ok(out)) => return Ok(out),
                Ok(Err(why)) => return Err(failed(args, None, &why)),
                Err(e)
                    if e.kind() == std::io::ErrorKind::ExecutableFileBusy
                        && try_again(&mut tries, stop) =>
                {
                    tokio::task::yield_now().await;
                }
                Err(e) => return Err(TreeError::io(&self.program, e)),
            }
        }
    }

    /// [`Git::run`] for a command that reaches the forge.
    pub(crate) async fn run_remote<I, S>(&self, cwd: &Path, args: I, stop: &Stop) -> Result<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let args: Vec<OsString> = args.into_iter().map(|a| a.as_ref().to_owned()).collect();
        let out = self.stoppable_env(cwd, &args, &[], stop, Some(&FORGE_ANSWER), None);
        let out = Out::from(out.await?);
        if out.ok {
            Ok(out.stdout)
        } else {
            Err(failed(&args, out.code, &out.stderr))
        }
    }

    /// Run and return stdout bytes unchanged, including non-UTF-8 patch content.
    pub fn run_bytes_env<I, S>(
        &self,
        cwd: &Path,
        args: I,
        env: &[(&str, &OsStr)],
    ) -> Result<Vec<u8>>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let args: Vec<OsString> = args.into_iter().map(|a| a.as_ref().to_owned()).collect();
        let out = self.raw_output_env(cwd, &args, env)?;
        if out.status.success() {
            Ok(out.stdout)
        } else {
            Err(failed(
                &args,
                out.status.code(),
                &String::from_utf8_lossy(&out.stderr),
            ))
        }
    }

    /// Run and fail unless it exits 0; returns stdout.
    pub fn run<I, S>(&self, cwd: &Path, args: I) -> Result<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.run_env(cwd, args, &[])
    }

    /// [`Git::run`] with extra environment.
    pub fn run_env<I, S>(&self, cwd: &Path, args: I, env: &[(&str, &OsStr)]) -> Result<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let args: Vec<OsString> = args.into_iter().map(|a| a.as_ref().to_owned()).collect();
        let out = self.output_env(cwd, &args, env)?;
        if out.ok {
            Ok(out.stdout)
        } else {
            Err(failed(&args, out.code, &out.stderr))
        }
    }

    /// `true` when the command exits 0.
    pub fn check<I, S>(&self, cwd: &Path, args: I) -> Result<bool>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        Ok(self.output(cwd, args)?.ok)
    }
}

fn failed(args: &[OsString], code: Option<i32>, stderr: &str) -> TreeError {
    let args: Vec<_> = args.iter().map(|a| a.to_string_lossy()).collect();
    TreeError::Git {
        args: args.join(" "),
        code,
        stderr: stderr.trim().to_string(),
    }
}

/// Git operations owned by Trees must name their repository explicitly.
#[derive(Debug, Clone)]
pub(crate) struct TreeGit {
    pub(crate) git: Git,
    /// Ends a command that waits on the forge.
    pub(crate) stop: Stop,
    /// The longest that such a command waits. None: its caller ends it with `stop`.
    pub(crate) answer: Option<&'static Wait>,
}

type GitInvocation = (Vec<OsString>, Vec<(String, OsString)>);

impl TreeGit {
    /// Run under the turn's `stop`, with the settings of its host.
    pub(crate) fn under(&mut self, stop: Stop) {
        self.git.host = stop.clone();
        self.stop = stop;
    }

    pub(crate) fn checkout_git_dir(&self, cwd: &Path) -> Result<Option<PathBuf>> {
        let dotgit = cwd.join(".git");
        let dir = if dotgit.is_dir() {
            dotgit
        } else if let Some(dir) = crate::git_dir(cwd) {
            dir
        } else {
            return Ok(None);
        };
        let dir = match dir.canonicalize() {
            Ok(dir) => dir,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(TreeError::io(&dir, e)),
        };
        Ok(dir.join("HEAD").is_file().then_some(dir))
    }

    fn args_env<I, S>(&self, cwd: &Path, args: I, env: &[(&str, &OsStr)]) -> Result<GitInvocation>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let git_dir = self
            .checkout_git_dir(cwd)?
            .ok_or_else(|| TreeError::Invalid(format!("invalid checkout {}", cwd.display())))?;
        let mut argv = Vec::new();
        let mut vars: Vec<_> = env
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_owned()))
            .collect();
        {
            vars.push(("GIT_DIR".into(), git_dir.into_os_string()));
            vars.push((
                "GIT_WORK_TREE".into(),
                cwd.canonicalize()
                    .map_err(|e| TreeError::io(cwd, e))?
                    .into_os_string(),
            ));
        }
        argv.extend(args.into_iter().map(|a| a.as_ref().to_owned()));
        Ok((argv, vars))
    }

    /// [`TreeGit::output`] for a command that reaches the forge.
    pub(crate) async fn remote_output<I, S>(&self, cwd: &Path, args: I) -> Result<Out>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        Ok(Out::from(
            self.stoppable_output(cwd, args, self.answer, None).await?,
        ))
    }

    /// Preserve Git's exit status and byte output for commands with meaningful nonzero exits.
    pub(crate) async fn stoppable_output<I, S>(
        &self,
        cwd: &Path,
        args: I,
        wait: Option<&Wait>,
        prefix: Option<Prefix<'_>>,
    ) -> Result<std::process::Output>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let (args, vars) = self.args_env(cwd, args, &[])?;
        let vars: Vec<_> = vars
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_os_str()))
            .collect();
        self.git
            .stoppable_env(cwd, &args, &vars, &self.stop, wait, prefix)
            .await
    }

    /// [`TreeGit::run_bytes_env`] for a local command that a controller's end stops.
    pub(crate) async fn stoppable_bytes<I, S>(&self, cwd: &Path, args: I) -> Result<Vec<u8>>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.stoppable_first(cwd, args, None).await
    }

    /// [`TreeGit::stoppable_bytes`], but no more than the first `most`.
    pub(crate) async fn stoppable_first<I, S>(
        &self,
        cwd: &Path,
        args: I,
        most: Option<u64>,
    ) -> Result<Vec<u8>>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let args: Vec<OsString> = args.into_iter().map(|a| a.as_ref().to_owned()).collect();
        let out = self
            .stoppable_output(cwd, &args, None, most.map(Prefix::Bytes))
            .await?;
        // Git fails where nobody reads on.
        let full = most.is_some_and(|most| out.stdout.len() as u64 >= most);
        if full || out.status.success() {
            Ok(out.stdout)
        } else {
            let stderr = String::from_utf8_lossy(&out.stderr);
            Err(failed(&args, out.status.code(), &stderr))
        }
    }

    /// [`TreeGit::run`] for a command that reaches the forge.
    pub(crate) async fn remote<I, S>(&self, cwd: &Path, args: I) -> Result<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let args: Vec<OsString> = args.into_iter().map(|a| a.as_ref().to_owned()).collect();
        let out = self.remote_output(cwd, &args).await?;
        if out.ok {
            Ok(out.stdout)
        } else {
            Err(failed(&args, out.code, &out.stderr))
        }
    }

    pub(crate) fn output<I, S>(&self, cwd: &Path, args: I) -> Result<Out>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.output_env(cwd, args, &[])
    }

    pub(crate) fn output_env<I, S>(
        &self,
        cwd: &Path,
        args: I,
        env: &[(&str, &OsStr)],
    ) -> Result<Out>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let (args, vars) = self.args_env(cwd, args, env)?;
        let vars: Vec<_> = vars
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_os_str()))
            .collect();
        self.git.output_env(cwd, args, &vars)
    }

    pub(crate) fn run<I, S>(&self, cwd: &Path, args: I) -> Result<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.run_env(cwd, args, &[])
    }

    pub(crate) fn run_env<I, S>(
        &self,
        cwd: &Path,
        args: I,
        env: &[(&str, &OsStr)],
    ) -> Result<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let (args, vars) = self.args_env(cwd, args, env)?;
        let vars: Vec<_> = vars
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_os_str()))
            .collect();
        self.git.run_env(cwd, args, &vars)
    }

    /// [`Git::read_env`] in the checkout at `cwd`.
    pub(crate) fn read<I, S, T>(
        &self,
        cwd: &Path,
        args: I,
        read: impl FnOnce(&mut dyn BufRead) -> std::io::Result<T>,
    ) -> Result<T>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let (args, vars) = self.args_env(cwd, args, &[])?;
        let vars: Vec<_> = vars
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_os_str()))
            .collect();
        self.git.read_env(cwd, &args, &vars, read)
    }

    pub(crate) fn run_bytes_env<I, S>(
        &self,
        cwd: &Path,
        args: I,
        env: &[(&str, &OsStr)],
    ) -> Result<Vec<u8>>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let (args, vars) = self.args_env(cwd, args, env)?;
        let vars: Vec<_> = vars
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_os_str()))
            .collect();
        self.git.run_bytes_env(cwd, args, &vars)
    }
}
