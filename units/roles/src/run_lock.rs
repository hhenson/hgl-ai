//! The lock that a capped run inherits, and the end of a run that outlived its role
//! (hgl-ai#2989). v2's agent held the turn lock this way (`crates/bridge/src/lock.rs`).
//!
//! The role gives its lock to the run at launch and keeps no copy. So the lock is held for
//! exactly as long as a process of the run lives, even when the role is killed. Whoever
//! holds the task's claim takes the lock before tree or git touches the checkout, and first
//! ends the processes that still hold it.
use crate::{
    Env,
    limits::{Limits, RUN_GRACE, RUN_KILL_WAIT},
};
use anyhow::{Result, bail};
use std::{
    fs::{File, TryLockError},
    io::{Read as _, Seek as _, Write as _},
    os::fd::AsRawFd as _,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::time::{Instant, sleep};

/// Names the run in its environment, for a child that closed the lock (Linux).
const RUN_ENV: &str = "HGL_AI_RUN";

pub struct RunLock {
    path: PathBuf,
    env: Env,
}

/// The lock, held by this role: no process of an earlier run is left.
pub struct Idle(File);

impl RunLock {
    /// The caller holds the claim on `key`, so any other holder is a run's.
    pub fn new(env: &Env, key: &str) -> Result<Self> {
        Ok(Self {
            path: crate::turn::state_dir(env)?.join(format!("{key}.run.lock")),
            env: env.clone(),
        })
    }

    /// Take the lock, ending what is left of an earlier run. `in-use` where a process
    /// survives or cannot be found: nothing may read or commit the tree then.
    pub async fn settle(&self) -> Result<Idle> {
        let mut file = crate::turn::open_lock(&self.path)?;
        let mut run = String::new();
        (&file).take(64).read_to_string(&mut run)?;
        let run = Some(run).filter(|r| !r.is_empty());
        // The processes left, or none once this role has the lock. A lock that is held
        // with no holder found is never taken for free.
        let left = || -> Result<Option<Vec<i32>>> {
            let taken = taken(&file)?;
            if taken && run.is_none() {
                return Ok(None);
            }
            let left = members(&self.path, &file, run.as_deref())?;
            Ok((!taken || !left.is_empty()).then_some(left))
        };
        for (signal, wait) in [(libc::SIGTERM, RUN_GRACE), (libc::SIGKILL, RUN_KILL_WAIT)] {
            let Some(pids) = left()? else { break };
            let limits = Limits::read(&self.env);
            let shown = limits.shown(&wait);
            tracing::warn!(
                ?pids,
                signal,
                "ending a run that outlived its role; {shown}"
            );
            pids.into_iter().for_each(|pid| end(pid, signal));
            let until = Instant::now() + limits.get(&wait);
            while left()?.is_some() && Instant::now() < until {
                sleep(Duration::from_millis(50)).await;
            }
        }
        if left()?.is_some() {
            bail!("in-use");
        }
        file.set_len(0)?;
        file.rewind()?;
        Ok(Idle(file))
    }
}

impl Idle {
    /// Hand the lock to the command's process. Drop `cmd` once it is spawned: until then
    /// this role holds the lock too.
    pub fn give(self, cmd: &mut tokio::process::Command) -> Result<()> {
        let Self(mut file) = self;
        let run = uuid::Uuid::new_v4().simple().to_string();
        file.write_all(run.as_bytes())?;
        cmd.env(RUN_ENV, run);
        // SAFETY: fcntl(2) is async-signal-safe, and the closure keeps the file open.
        unsafe {
            cmd.pre_exec(move || {
                // Only the child's copy of the descriptor stays open across its exec.
                if libc::fcntl(file.as_raw_fd(), libc::F_SETFD, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Ok(())
    }
}

fn taken(file: &File) -> Result<bool> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(e)) => Err(e.into()),
    }
}

/// The live processes of the run, never this one: those that hold the lock's file, and
/// those that carry the run's name.
#[cfg(target_os = "linux")]
fn members(_path: &Path, file: &File, run: Option<&str>) -> Result<Vec<i32>> {
    use std::os::unix::fs::MetadataExt as _;
    let id = |m: std::fs::Metadata| (m.dev(), m.ino());
    let lock = id(file.metadata()?);
    let name = run.map(|r| format!("{RUN_ENV}={r}").into_bytes());
    let me = std::process::id() as i32;
    let mut found = Vec::new();
    for entry in std::fs::read_dir("/proc")? {
        let entry = entry?;
        let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse().ok()) else {
            continue;
        };
        if pid == me {
            continue;
        }
        // Another user's process, a zombie and one that just ended read as empty.
        let holds = std::fs::read_dir(entry.path().join("fd")).is_ok_and(|fds| {
            fds.flatten()
                .any(|fd| std::fs::metadata(fd.path()).is_ok_and(|m| id(m) == lock))
        });
        let named = || {
            name.as_ref().is_some_and(|name| {
                std::fs::read(entry.path().join("environ"))
                    .is_ok_and(|env| env.split(|b| *b == 0).any(|v| v == name))
            })
        };
        if holds || named() {
            found.push(pid);
        }
    }
    Ok(found)
}

/// Without `/proc`: the holders of the lock's file, by `lsof`.
#[cfg(not(target_os = "linux"))]
fn members(path: &Path, _file: &File, _run: Option<&str>) -> Result<Vec<i32>> {
    let list = |program: &str| {
        std::process::Command::new(program)
            .args(["-F", "p", "--"])
            .arg(path)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
    };
    // lsof exits 1 when nothing matches.
    let out = list("/usr/sbin/lsof").or_else(|_| list("lsof"))?;
    let me = std::process::id() as i32;
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.strip_prefix('p')?.parse().ok())
        .filter(|pid| *pid != me && *pid > 1)
        .collect())
}

fn end(pid: i32, signal: libc::c_int) {
    // SAFETY: kill(2) and getpgid(2) read and write no memory.
    unsafe {
        // `/proc` names every process of the run. Elsewhere a child can hide by closing
        // the lock, so the holder's group goes with it. Cap leads a group of its own.
        if cfg!(not(target_os = "linux")) {
            let group = libc::getpgid(pid);
            if group > 1 && group != libc::getpgrp() {
                libc::kill(-group, signal);
            }
        }
        libc::kill(pid, signal);
    }
}

// Without `/proc`, settling starts lsof.
#[cfg(all(test, feature = "integration"))]
mod tests {
    use super::*;

    fn lock(dir: &tempfile::TempDir) -> RunLock {
        let env = [("XDG_STATE_HOME".into(), dir.path().into())].into();
        RunLock::new(&env, "host-a=demo=12").unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn a_lock_whose_holder_cannot_be_ended_is_in_use() {
        let dir = tempfile::tempdir().unwrap();
        let runs = lock(&dir);
        // This process is never a member, so its other descriptor stands for a survivor.
        let held = runs.settle().await.unwrap();
        assert_eq!(runs.settle().await.err().unwrap().to_string(), "in-use");
        drop(held);
        runs.settle().await.unwrap();
    }
}
