//! A thin runner over the `git` command line (docs/design.md §1: no git library).

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::{Result, TreeError};

/// How to run `git`: the program and extra environment (tests isolate the user's config).
#[derive(Debug, Clone)]
pub struct Git {
    #[cfg(test)]
    pub(crate) script: Option<crate::scripted::Script>,
    pub program: PathBuf,
    pub env: Vec<(OsString, OsString)>,
}

impl Default for Git {
    fn default() -> Self {
        Git {
            #[cfg(test)]
            script: None,
            program: PathBuf::from("git"),
            env: Vec::new(),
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
        let out = self.raw_output_env(cwd, args, env)?;
        Ok(Out {
            ok: out.status.success(),
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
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
        let invocation = match args.as_slice() {
            [flag, _, rest @ ..] if flag == "--git-dir" => rest,
            other => other,
        };
        let remote = match invocation.first().and_then(|s| s.to_str()) {
            Some("fetch" | "ls-remote" | "push" | "clone") => true,
            // update --init can clone a new repository or fetch a missing pin.
            Some("submodule") => invocation
                .iter()
                .take_while(|arg| *arg != "--")
                .any(|arg| arg == "update"),
            _ => false,
        };
        // A program exec'd while it is open for writing fails with ETXTBSY before it
        // runs (hgl-ai#1083: on a busy build host a just-written test `git` wrapper is
        // opened for writing again by another process between its write and its first
        // exec). Nothing ran, so retrying is side-effect-free; a program that stays
        // busy fails as before. No sleep: the failed spawn and a yield are the pacing.
        let mut busy = None;
        for _ in 0..200 {
            let mut command = self.command(cwd, &args, env);
            command.stdin(Stdio::null());
            let result = if remote {
                crate::git_remote::output(&mut command)
            } else {
                command.output()
            };
            match result {
                Ok(out) => return Ok(out),
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                    busy = Some(e);
                    std::thread::yield_now();
                }
                Err(e) => return Err(TreeError::io(&self.program, e)),
            }
        }
        Err(TreeError::io(
            &self.program,
            busy.expect("busy after 200 attempts"),
        ))
    }

    fn command(&self, cwd: &Path, args: &[OsString], env: &[(&str, &OsStr)]) -> Command {
        let mut command = Command::new(&self.program);
        command
            .args(args)
            .current_dir(cwd)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_COMMON_DIR")
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            .envs(env.iter().map(|(k, v)| (k, v)))
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("LC_ALL", "C");
        command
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
            Err(TreeError::Git {
                args: args
                    .iter()
                    .map(|a| a.to_string_lossy())
                    .collect::<Vec<_>>()
                    .join(" "),
                code: out.status.code(),
                stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            })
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
            Err(TreeError::Git {
                args: args
                    .iter()
                    .map(|a| a.to_string_lossy())
                    .collect::<Vec<_>>()
                    .join(" "),
                code: out.code,
                stderr: out.stderr.trim().to_string(),
            })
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

/// Git operations owned by Trees must name their repository explicitly.
#[derive(Debug)]
pub(crate) struct TreeGit {
    pub(crate) git: Git,
    pub(crate) clones: PathBuf,
}

type GitInvocation = (Vec<OsString>, Vec<(String, OsString)>);

impl TreeGit {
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
        // A shared clone, or a submodule's repository in one of its worktrees.
        let bare = cwd.parent() == Some(self.clones.as_path());
        let module = !bare && cwd.starts_with(&self.clones);
        let git_dir = if bare || module {
            cwd.to_path_buf()
        } else {
            self.checkout_git_dir(cwd)?
                .ok_or_else(|| TreeError::Invalid(format!("invalid checkout {}", cwd.display())))?
        };
        let mut argv = Vec::new();
        let mut vars: Vec<_> = env
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_owned()))
            .collect();
        if bare {
            // The clone lock covers this object store. A Git environment inherited
            // from another checkout must not redirect writes or supply objects.
            vars.push((
                "GIT_OBJECT_DIRECTORY".into(),
                cwd.join("objects").into_os_string(),
            ));
            vars.push(("GIT_ALTERNATE_OBJECT_DIRECTORIES".into(), OsString::new()));
            argv.extend([OsString::from("--git-dir"), git_dir.into_os_string()]);
        } else {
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

    /// Delete the ref `name`, which is at `old`, and its log. Git holds the ref's lock while
    /// `held` runs, so no other Git changes either. An error of `held` leaves both. No hook
    /// runs.
    pub(crate) fn delete_ref_holding(
        &self,
        cwd: &Path,
        name: &str,
        old: &str,
        held: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        use std::io::{BufRead as _, BufReader, Read as _, Seek as _, Write as _};
        let args = ["-c", "core.hooksPath=/dev/null", "update-ref", "--stdin"];
        let (args, vars) = self.args_env(cwd, args, &[])?;
        let vars: Vec<_> = vars
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_os_str()))
            .collect();
        let failed = |e| TreeError::io(&self.git.program, e);
        // A file, not a pipe: Git never waits for someone to read what it has to say.
        let mut errors = tempfile::tempfile().map_err(failed)?;
        let mut child = self
            .git
            .command(cwd, &args, &vars)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(errors.try_clone().map_err(failed)?)
            .spawn()
            .map_err(failed)?;
        let mut input = child.stdin.take().expect("a piped stdin");
        let mut answers = BufReader::new(child.stdout.take().expect("a piped stdout"));
        // A Git that stopped closes its end: its answer is missing, and stderr says why.
        let mut ask = |lines: &str, answer: &str| -> bool {
            let mut line = String::new();
            let sent = input
                .write_all(lines.as_bytes())
                .and_then(|()| input.flush());
            while sent.is_ok() && answers.read_line(&mut line).is_ok_and(|n| n > 0) {
                if line.trim_end() == answer {
                    return true;
                }
                line.clear();
            }
            false
        };
        let locked = ask(
            &format!("start\ndelete {name} {old}\nprepare\n"),
            "prepare: ok",
        );
        let done = if locked { held() } else { Ok(()) };
        let deleted = locked && done.is_ok() && ask("commit\n", "commit: ok");
        // Without a commit, the end of its input makes Git give the lock back.
        drop(input);
        drop(answers);
        let status = child.wait().map_err(failed)?;
        done?;
        if deleted && status.success() {
            return Ok(());
        }
        let mut why = Vec::new();
        let _ = errors.rewind().and_then(|()| errors.read_to_end(&mut why));
        let why = String::from_utf8_lossy(&why);
        Err(TreeError::Git {
            args: format!("update-ref --stdin: delete {name}"),
            code: status.code(),
            stderr: why.trim().to_string(),
        })
    }

    pub(crate) fn check<I, S>(&self, cwd: &Path, args: I) -> Result<bool>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        Ok(self.output(cwd, args)?.ok)
    }
}
