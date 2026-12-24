//! The lock that a capped run inherits, and the end of a run that outlived its role
//! (hgl-ai#2989). v2's agent held the turn lock this way (`crates/bridge/src/lock.rs`).
//!
//! The role gives its lock to the run at launch and keeps no copy. So the lock is held for
//! exactly as long as a process of the run lives, even when the role is killed. Whoever
//! holds the task's claim takes the lock before tree or git touches the checkout, and first
//! ends the processes that still hold it.
use crate::{
    Env,
    limits::{Limits, RUN_GRACE, RUN_KILL_WAIT, RUN_POLL_MS},
};
use anyhow::{Result, bail};
use std::{
    collections::{BTreeMap, BTreeSet},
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

/// One process. Its number alone can be another one's by the time it is signalled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Proc {
    pid: i32,
    /// When it started, in the system's own unit.
    started: u64,
}

impl Proc {
    fn of(pid: i32) -> Option<Self> {
        let started = started(pid)?;
        Some(Self { pid, started })
    }
    fn lives(&self) -> bool {
        Self::of(self.pid) == Some(*self)
    }
}

/// What is left of a run and may be signalled.
#[derive(Debug, Default)]
struct Left {
    procs: Vec<Proc>,
    groups: Vec<i32>,
}

/// The process groups that holders of the lock were seen in, each with the processes known
/// to be of the run. A child that closed the lock is found by its group alone where there
/// is no `/proc`, also once the holder is gone.
#[derive(Default)]
struct Groups(BTreeMap<i32, BTreeSet<Proc>>);

#[cfg_attr(target_os = "linux", allow(dead_code))]
impl Groups {
    fn hold(&mut self, group: i32, holder: Proc) {
        self.0.entry(group).or_default().insert(holder);
    }

    /// The groups that are still the run's, by the live processes `all` with their groups:
    /// a known one is in it, so its number was not given to another. One with only unknown
    /// processes stays here, unproven: it is not signalled, and the run is not gone. One
    /// without any is dropped.
    fn proven(&mut self, all: &[(i32, Proc)]) -> Vec<i32> {
        let mut proven = Vec::new();
        self.0.retain(|group, known| {
            let now: Vec<Proc> = all
                .iter()
                .filter(|(of, _)| of == group)
                .map(|(_, p)| *p)
                .collect();
            if now.iter().any(|p| known.contains(p)) {
                known.extend(&now);
                proven.push(*group);
            }
            !now.is_empty()
        });
        proven
    }
}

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
        let mut groups = Groups::default();
        // The processes left, or none once this role has the lock. A lock that is held
        // with no holder found is never taken for free.
        let mut left = || -> Result<Option<Left>> {
            let taken = taken(&file)?;
            if taken && run.is_none() {
                return Ok(None);
            }
            let left = members(&self.path, &file, run.as_deref(), &mut groups)?;
            let some = !left.procs.is_empty() || !groups.0.is_empty();
            Ok((!taken || some).then_some(left))
        };
        for (signal, wait) in [(libc::SIGTERM, RUN_GRACE), (libc::SIGKILL, RUN_KILL_WAIT)] {
            if left()?.is_none() {
                break;
            }
            // This can wait for the settings' lock. So look again before the signal.
            let limits = Limits::read(&self.env);
            let Some(found) = left()? else { break };
            end(&found, signal);
            let shown = limits.shown(&wait);
            tracing::warn!(
                ?found,
                signal,
                "ending a run that outlived its role; {shown}"
            );
            let poll = Duration::from_millis(limits.count(&RUN_POLL_MS));
            let until = Instant::now() + limits.get(&wait);
            while left()?.is_some() && Instant::now() < until {
                sleep(poll).await;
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

#[cfg(target_os = "linux")]
fn started(pid: i32) -> Option<u64> {
    hgl_ai_kit::adaptor::proc::started(pid)
}

/// The live processes of the run, never this one: those that hold the lock's file, and
/// those that carry the run's name.
#[cfg(target_os = "linux")]
fn members(_path: &Path, file: &File, run: Option<&str>, _groups: &mut Groups) -> Result<Left> {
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
        let Some(proc) = Proc::of(pid) else {
            continue;
        };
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
        // The same process before and after: what was read is of no other one.
        if (holds || named()) && proc.lives() {
            found.push(proc);
        }
    }
    Ok(Left {
        procs: found,
        groups: Vec::new(),
    })
}

/// What libproc says of a live process, not of a zombie.
#[cfg(not(target_os = "linux"))]
fn info(pid: i32) -> Option<libc::proc_bsdinfo> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: `info` has room for `size` bytes, and any bytes are a valid value of it.
    let (n, info) = unsafe {
        let to = info.as_mut_ptr().cast();
        let n = libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, to, size);
        (n, info.assume_init())
    };
    (n == size && info.pbi_status != libc::SZOMB).then_some(info)
}

/// In microseconds.
#[cfg(not(target_os = "linux"))]
fn started(pid: i32) -> Option<u64> {
    let info = info(pid)?;
    Some(info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec)
}

/// Every live process that can be seen, with its group.
#[cfg(not(target_os = "linux"))]
fn all() -> Result<Vec<(i32, Proc)>> {
    let mut pids: Vec<libc::pid_t> = vec![0; 1024];
    loop {
        let size = size_of_val(pids.as_slice()) as libc::c_int;
        // SAFETY: `pids` has room for `size` bytes, and the call writes no more.
        let n = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), size) };
        if n <= 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        // A full buffer may lack some.
        if (n as usize) < pids.len() {
            pids.truncate(n as usize);
            break;
        }
        pids.resize(pids.len() * 2, 0);
    }
    let of = |pid: i32| {
        let info = info(pid)?;
        let started = info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec;
        Some((info.pbi_pgid as i32, Proc { pid, started }))
    };
    Ok(pids.into_iter().filter_map(of).collect())
}

/// Without `/proc`: the holders of the lock's file, by `lsof`, and their groups.
#[cfg(not(target_os = "linux"))]
fn members(path: &Path, _file: &File, _run: Option<&str>, groups: &mut Groups) -> Result<Left> {
    let mut procs: Vec<Proc> = holders(path)?.into_iter().filter_map(Proc::of).collect();
    if !procs.is_empty() {
        // The same process before and after a list that has it: it is the holder.
        let again = holders(path)?;
        procs.retain(|p| again.contains(&p.pid) && p.lives());
    }
    for p in &procs {
        // SAFETY: getpgid(2) and getpgrp(2) read and write no memory.
        let (group, own) = unsafe { (libc::getpgid(p.pid), libc::getpgrp()) };
        // Cap leads a group of its own.
        if group > 1 && group != own && p.lives() {
            groups.hold(group, *p);
        }
    }
    let proven = if groups.0.is_empty() {
        Vec::new()
    } else {
        groups.proven(&all()?)
    };
    Ok(Left {
        procs,
        groups: proven,
    })
}

#[cfg(not(target_os = "linux"))]
fn holders(path: &Path) -> Result<Vec<i32>> {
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

fn end(left: &Left, signal: libc::c_int) {
    for group in &left.groups {
        // SAFETY: kill(2) reads and writes no memory.
        unsafe { libc::kill(-group, signal) };
    }
    for p in left.procs.iter().filter(|p| p.lives()) {
        // SAFETY: as above.
        unsafe { libc::kill(p.pid, signal) };
    }
}

#[cfg(test)]
mod left {
    use super::*;

    #[test]
    fn a_number_that_another_process_has_now_is_not_signalled() {
        let me = Proc::of(std::process::id() as i32).unwrap();
        assert!(me.lives());
        let gone = Proc {
            started: me.started + 1,
            ..me
        };
        assert!(!gone.lives());
        let left = Left {
            procs: vec![gone],
            groups: vec![],
        };
        // It would end this test.
        end(&left, libc::SIGKILL);
    }

    #[test]
    fn a_group_is_the_run_s_for_as_long_as_a_known_process_is_in_it() {
        let p = |pid, started| Proc { pid, started };
        let mut groups = Groups::default();
        groups.hold(10, p(10, 1));
        // The holder's child closed the lock. It is known from here on.
        assert_eq!(groups.proven(&[(10, p(10, 1)), (10, p(11, 2))]), [10]);
        // The holder is gone and the child has a child.
        assert_eq!(groups.proven(&[(10, p(11, 2)), (10, p(12, 3))]), [10]);
        // Only processes that nobody knows: no signal, and the run is not gone.
        assert!(groups.proven(&[(10, p(10, 9)), (20, p(12, 3))]).is_empty());
        assert_eq!(groups.0.len(), 1);
        assert!(groups.proven(&[(20, p(20, 1))]).is_empty());
        assert!(groups.0.is_empty());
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

    /// hgl-ai#4880: the holder ends at TERM, and its child neither ends nor has the lock.
    #[tokio::test(start_paused = true)]
    async fn a_child_that_closed_the_lock_is_ended_after_its_holder() {
        use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, BufReader};
        let dir = tempfile::tempdir().unwrap();
        let runs = lock(&dir);
        let idle = runs.settle().await.unwrap();
        let fd = idle.0.as_raw_fd();
        // `sh` may take no descriptor of two digits.
        let mut cmd = tokio::process::Command::new("bash");
        let child = format!("trap '' TERM; exec {fd}>&-; echo up; exec cat");
        cmd.args(["-c", &format!("({child}) <&0 & wait")])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .process_group(0)
            .kill_on_drop(true);
        idle.give(&mut cmd).unwrap();
        let mut holder = cmd.spawn().unwrap();
        drop(cmd);
        let _open = holder.stdin.take().unwrap();
        let mut out = BufReader::new(holder.stdout.take().unwrap());
        let mut text = String::new();
        out.read_line(&mut text).await.unwrap();
        assert_eq!(text, "up\n");
        runs.settle().await.unwrap();
        // The pipe ends with the last process that has it.
        out.read_to_string(&mut text).await.unwrap();
        assert_eq!(text, "up\n");
    }
}
