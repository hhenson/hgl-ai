//! The lock that a capped run inherits, and the end of a run that outlived its role
//! (hgl-ai#2989). v2's agent held the turn lock this way (`crates/bridge/src/lock.rs`).
//!
//! The role gives its lock to the run at launch and keeps no copy. The lock is held
//! until the last holder exits or closes it. Before tree or git touches the checkout,
//! the claimant also checks for children that closed their copy: on Linux by the control
//! group of the run (`slice.rs`), on macOS by its process groups.
use crate::{
    Env,
    limits::{Limits, RUN_GRACE, RUN_KILL_WAIT, RUN_POLL_MS},
};
use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{File, TryLockError},
    io::{Seek as _, Write as _},
    os::fd::AsRawFd as _,
    path::PathBuf,
    time::Duration,
};
use tokio::time::{Instant, sleep};

#[cfg(target_os = "macos")]
mod registration;
#[cfg(target_os = "linux")]
mod slice;

/// Names the run in its environment, which bridge looks for (Linux).
const RUN_ENV: &str = "HGL_AI_RUN";
/// Where the control groups are, for the tests alone: the program has no such setting.
#[cfg(all(target_os = "linux", feature = "integration"))]
const CGROUPS_ENV: &str = "HGL_AI_TEST_CGROUPS";

pub struct RunLock {
    path: PathBuf,
    env: Env,
}

/// The lock, held by this role: no process of an earlier run is left.
pub struct Idle(File, PathBuf);

/// One process. Its number alone can be another one's by the time it is signalled.
#[cfg_attr(target_os = "linux", allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct Proc {
    pid: i32,
    /// What no later process with the number has: its unique ID, which only rises until the
    /// next boot.
    token: u64,
}

/// What is left of a run, each with what binds a signal to that process alone.
#[cfg(not(target_os = "linux"))]
type Found = BTreeMap<Proc, imp::Bound>;

/// A live process of a group, and the token of the process that started it.
#[cfg_attr(target_os = "linux", allow(dead_code))]
struct Member {
    proc: Proc,
    parent: u64,
}

/// One look at a group.
#[cfg_attr(target_os = "linux", allow(dead_code))]
struct Now {
    live: Vec<Member>,
    /// Those that were in the group before the first of `live` was looked up, and still were
    /// after the last. While one is there, the group's number is given to no other group.
    steady: BTreeSet<Proc>,
    /// Proven to have no process that can run. Finding none alive is no proof: one can start
    /// another and end while it is looked up.
    gone: bool,
}

/// The launch groups and groups that holders were seen in, each with the processes known
/// to be of the run. A child that closed the lock is found by its group alone where there
/// is no `/proc`, also once the holder is gone.
#[cfg_attr(target_os = "linux", allow(dead_code))]
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
struct Groups(BTreeMap<i32, BTreeSet<Proc>>);

#[cfg_attr(target_os = "linux", allow(dead_code))]
impl Groups {
    fn hold(&mut self, group: i32, holder: Option<Proc>) {
        self.0.entry(group).or_default().extend(holder);
    }

    /// The live processes of the run in its groups: a known one, one that a known one
    /// started, and where such a one was there all the time, all that were seen with it. A
    /// group with only unknown ones stays here, unproven: nothing in it is signalled, and
    /// the run is not gone.
    fn proven(&mut self, mut see: impl FnMut(i32) -> Result<Now>) -> Result<Vec<Proc>> {
        let mut proven = Vec::new();
        let groups: Vec<i32> = self.0.keys().copied().collect();
        for group in groups {
            let now = see(group)?;
            let known = self.0.entry(group).or_default();
            let of_run =
                |m: &&Member| known.contains(&m.proc) || known.iter().any(|k| k.token == m.parent);
            let own: Vec<Proc> = now.live.iter().filter(of_run).map(|m| m.proc).collect();
            if !own.is_empty() {
                let one_group = own.iter().any(|p| now.steady.contains(p));
                let all = now.live.iter().map(|m| m.proc);
                let admitted: Vec<Proc> = if one_group { all.collect() } else { own };
                known.extend(&admitted);
                proven.extend(admitted);
                continue;
            }
            // No process gets the number of a group that there is. So a leader that is
            // younger than all of the run leads another group.
            let younger = |m: &Member| known.iter().all(|k| k.token < m.proc.token);
            let mut live = now.live.iter();
            let anew = !known.is_empty() && live.any(|m| m.proc.pid == group && younger(m));
            if now.gone || anew {
                self.0.remove(&group);
            }
        }
        Ok(proven)
    }
}

/// The groups of a run that could not be ended, for the next try.
#[cfg_attr(target_os = "linux", allow(dead_code))]
#[derive(Serialize, Deserialize)]
struct Kept {
    /// Numbers and tokens hold for one boot.
    boot: String,
    groups: Groups,
}

fn boot() -> Result<String> {
    hgl_ai_kit::way::boot_id().context("no boot id")
}

impl RunLock {
    /// The caller holds the claim on `key`, so any other holder is a run's.
    pub fn new(env: &Env, key: &str) -> Result<Self> {
        Ok(Self {
            path: crate::turn::state_dir(env)?.join(format!("{key}.run.lock")),
            env: env.clone(),
        })
    }
}

#[cfg_attr(target_os = "linux", allow(dead_code))]
impl RunLock {
    fn kept(&self) -> PathBuf {
        self.path.with_extension("groups")
    }

    fn load(&self) -> Result<Groups> {
        let text = match std::fs::read(self.kept()) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Groups::default()),
            Err(e) => return Err(e).context("the process groups of an earlier run"),
        };
        let kept: Kept =
            serde_json::from_slice(&text).context("the process groups of an earlier run")?;
        Ok(if kept.boot == boot()? {
            kept.groups
        } else {
            Groups::default()
        })
    }

    fn keep(&self, groups: &Groups) -> Result<()> {
        let file = self.kept();
        if groups.0.is_empty() {
            return match std::fs::remove_file(file) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
                _ => Ok(()),
            };
        }
        let kept = Kept {
            boot: boot()?,
            groups: groups.clone(),
        };
        let mut tmp =
            tempfile::NamedTempFile::new_in(file.parent().context("no state directory")?)?;
        tmp.write_all(&serde_json::to_vec(&kept)?)?;
        tmp.persist(file)?;
        Ok(())
    }
}

#[cfg(target_os = "linux")]
impl RunLock {
    fn record(&self) -> PathBuf {
        self.path.with_extension("slice")
    }

    /// Take the lock, ending what is left of an earlier run. `in-use`, with the reason below
    /// it, where a process survives or that cannot be told: nothing may read or commit the
    /// tree then.
    pub async fn settle(&self) -> Result<Idle> {
        let mut file = crate::turn::open_lock(&self.path)?;
        self.end(&file).await.context("in-use")?;
        // Before the next launch, whose cap writes its own.
        match std::fs::remove_file(self.record()) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        file.set_len(0)?;
        file.rewind()?;
        Ok(Idle(file, self.path.clone()))
    }

    fn cgroups(&self) -> PathBuf {
        #[cfg(feature = "integration")]
        if let Some(root) = self.env.get(std::ffi::OsStr::new(CGROUPS_ENV)) {
            return root.into();
        }
        "/sys/fs/cgroup".into()
    }

    /// The slice of an earlier run, while a process is in it or cap can still start one.
    fn left(&self, file: &File) -> Result<Option<slice::Slice>> {
        // Cap has the lock until it ends, and starts nothing after that. So this look comes
        // first: a slice that is empty then stays empty.
        let ended = taken(file)?;
        let slice = slice::Slice::read(&self.record(), self.cgroups())?;
        if slice.is_none() {
            // A launch writes the record before the run ID. So an ID alone is of a program
            // from before the records, whose run no slice names (hgl-ai#6097).
            let mut run = [0; 64];
            let n = std::os::unix::fs::FileExt::read_at(file, &mut run, 0)?;
            if n > 0 && carried(&run[..n])? {
                bail!("a run that an earlier version started has not ended");
            }
        }
        let slice = slice.unwrap_or_else(|| slice::Slice::none(self.cgroups()));
        Ok((slice.populated()? || !ended).then_some(slice))
    }

    async fn end(&self, file: &File) -> Result<()> {
        for (kill, wait) in [(false, RUN_GRACE), (true, RUN_KILL_WAIT)] {
            if self.left(file)?.is_none() {
                return Ok(());
            }
            let limits = Limits::read(&self.env);
            let shown = limits.shown(&wait);
            tracing::warn!(kill, "ending a run that outlived its role; {shown}");
            let poll = Duration::from_millis(limits.count(&RUN_POLL_MS));
            let until = Instant::now() + limits.get(&wait);
            let mut sent = false;
            while let Some(slice) = self.left(file)? {
                // What the run starts to clean up after TERM may finish.
                if kill || !sent {
                    sent = slice.populated()?;
                    slice.signal(kill)?;
                }
                if Instant::now() >= until {
                    break;
                }
                sleep(poll).await;
            }
        }
        match self.left(file)? {
            Some(slice) if slice.populated()? => bail!("a process of an earlier run survives"),
            Some(_) => bail!("the cap of an earlier run has not ended"),
            None => Ok(()),
        }
    }
}

#[cfg(not(target_os = "linux"))]
impl RunLock {
    /// Take the lock, ending what is left of an earlier run. `in-use` where a process
    /// survives or cannot be found: nothing may read or commit the tree then.
    pub async fn settle(&self) -> Result<Idle> {
        self.settle_with(imp::members).await
    }

    async fn settle_with(
        &self,
        members: impl Fn(&std::path::Path, &File, Option<&str>, &mut Groups) -> Result<Found>,
    ) -> Result<Idle> {
        let mut file = crate::turn::open_lock(&self.path)?;
        #[cfg(target_os = "macos")]
        let _guard = registration::guard(&self.path)?;
        let mut groups = self.load()?;
        let mut saved = groups.clone();
        let mut marker = String::new();
        std::io::Read::read_to_string(&mut std::io::Read::take(&file, 64), &mut marker)?;
        let run = (!marker.is_empty()).then_some(marker.as_str());
        // The processes left that may be signalled, or none once this role has the lock. A
        // lock that is held with no holder found is never taken for free.
        let mut left = || -> Result<Option<Found>> {
            let taken = taken(&file)?;
            if taken && run.is_none() && groups.0.is_empty() {
                return Ok(None);
            }
            let found = members(&self.path, &file, run, &mut groups);
            // Before any signal, and also where the look failed: a later try goes on from it.
            if groups != saved {
                self.keep(&groups)?;
                saved = groups.clone();
            }
            let found = found?;
            // Without a known member there is nobody to signal or wait on
            // for TERM/KILL. Leave the unproven group for the next claim.
            if taken
                && found.is_empty()
                && !groups.0.is_empty()
                && groups.0.values().all(BTreeSet::is_empty)
            {
                bail!("in-use");
            }
            let some = !found.is_empty() || !groups.0.is_empty();
            Ok((!taken || some).then_some(found))
        };
        for (signal, wait) in [(libc::SIGTERM, RUN_GRACE), (libc::SIGKILL, RUN_KILL_WAIT)] {
            if left()?.is_none() {
                break;
            }
            // This can wait for the settings' lock. So look again before the signal.
            let limits = Limits::read(&self.env);
            let Some(mut found) = left()? else { break };
            let first: BTreeSet<Proc> = found.keys().copied().collect();
            let shown = limits.shown(&wait);
            tracing::warn!(
                ?first,
                signal,
                "ending a run that outlived its role; {shown}"
            );
            let poll = Duration::from_millis(limits.count(&RUN_POLL_MS));
            let until = Instant::now() + limits.get(&wait);
            let mut sent = BTreeSet::new();
            loop {
                for (p, bound) in &found {
                    // What the run starts to clean up after TERM may finish.
                    let meant = signal == libc::SIGKILL || first.contains(p);
                    if meant && !sent.contains(p) && bound.signal(signal) {
                        sent.insert(*p);
                    }
                }
                if Instant::now() >= until {
                    break;
                }
                sleep(poll).await;
                match left()? {
                    Some(now) => found = now,
                    None => break,
                }
            }
        }
        if left()?.is_some() {
            bail!("in-use");
        }
        self.keep(&Groups::default())?;
        file.set_len(0)?;
        file.rewind()?;
        Ok(Idle(file, self.path.clone()))
    }
}

impl Idle {
    /// Where cap has to write the slice of the run before it starts the command. Cap takes no
    /// link on the way.
    #[cfg(target_os = "linux")]
    pub fn slice_record(&self) -> Result<PathBuf> {
        let dir = self.1.parent().context("no state directory")?;
        let name = self.1.with_extension("slice");
        Ok(dir
            .canonicalize()?
            .join(name.file_name().context("no name")?))
    }

    /// Hand the lock to the command's process. Drop `cmd` once it is spawned: until then
    /// this role holds the lock too.
    pub fn give(self, cmd: &mut tokio::process::Command) -> Result<()> {
        let Self(mut file, path) = self;
        let run = uuid::Uuid::new_v4().simple().to_string();
        #[cfg(target_os = "macos")]
        registration::prepare(&path, cmd)?;
        // Cap replaces it. Empty, it says that no command was started.
        #[cfg(target_os = "linux")]
        std::fs::write(path.with_extension("slice"), "")?;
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

/// Whether a process has the ID of `run` in its environment. One that cannot be read is no
/// evidence.
#[cfg(target_os = "linux")]
fn carried(run: &[u8]) -> Result<bool> {
    let variable = [RUN_ENV.as_bytes(), b"=", run].concat();
    for entry in std::fs::read_dir("/proc")? {
        let env = std::fs::read(entry?.path().join("environ")).unwrap_or_default();
        if env.split(|byte| *byte == 0).any(|v| v == variable) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn taken(file: &File) -> Result<bool> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(e)) => Err(e.into()),
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    //! Without `/proc`: `lsof` and libproc. The declarations that libc lacks are as in
    //! `units/cap/src/procs.rs`.
    use super::{Found, Groups, Member, Now, Proc};
    use anyhow::Result;
    use std::{collections::BTreeSet, ffi::c_int, ffi::c_void, fs::File, path::Path};

    /// `PROC_PIDUNIQIDENTIFIERINFO` and its struct, from xnu's `bsd/sys/proc_info.h`.
    const PROC_PIDUNIQIDENTIFIERINFO: c_int = 17;

    #[repr(C)]
    struct Unique {
        uuid: [u8; 16],
        uniqueid: u64,
        /// Of the process that started it, also once it has another parent.
        puniqueid: u64,
        idversion: i32,
        orig_ppidversion: i32,
        reserve2: u64,
        reserve3: u64,
    }

    /// `audit_token_t`: `val[5]` is the number and `val[7]` its version, which no later
    /// process with the number has.
    #[repr(C)]
    struct AuditToken {
        val: [u32; 8],
    }

    unsafe extern "C" {
        /// 0 or an errno value. The kernel compares the version as it signals.
        fn proc_signal_with_audittoken(token: *mut AuditToken, signal: c_int) -> c_int;
        /// How many numbers it wrote. The kernel takes the list under one lock.
        fn proc_listpgrppids(group: libc::pid_t, buffer: *mut c_void, size: c_int) -> c_int;
    }

    fn pidinfo<T>(pid: i32, flavor: c_int, arg: u64) -> Option<T> {
        let size = size_of::<T>() as c_int;
        let mut info = std::mem::MaybeUninit::<T>::zeroed();
        // SAFETY: `info` has room for `size` bytes, and T is the plain struct of `flavor`.
        let n = unsafe { libc::proc_pidinfo(pid, flavor, arg, info.as_mut_ptr().cast(), size) };
        // SAFETY: the call filled the whole struct.
        (n == size).then(|| unsafe { info.assume_init() })
    }

    fn unique(pid: i32) -> Option<Unique> {
        pidinfo(pid, PROC_PIDUNIQIDENTIFIERINFO, 0)
    }

    /// A live process, with its group.
    fn look(pid: i32) -> Option<(i32, Member)> {
        let first = unique(pid)?;
        let info: libc::proc_bsdinfo = pidinfo(pid, libc::PROC_PIDTBSDINFO, 0)?;
        // The same process before and after: the group is of no other one.
        let same = unique(pid)?.uniqueid == first.uniqueid;
        (same && info.pbi_status != libc::SZOMB).then(|| {
            let token = first.uniqueid;
            let member = Member {
                proc: Proc { pid, token },
                parent: first.puniqueid,
            };
            (info.pbi_pgid as i32, member)
        })
    }

    /// Ended and not collected yet. The argument 1 makes the call answer for one.
    fn zombie(pid: i32) -> bool {
        pidinfo::<libc::proc_bsdinfo>(pid, libc::PROC_PIDTBSDINFO, 1)
            .is_some_and(|info| info.pbi_status == libc::SZOMB)
    }

    pub fn of(pid: i32) -> Option<Proc> {
        Some(look(pid)?.1.proc)
    }

    /// One process, by its unique ID. A later one with its number is never signalled.
    pub struct Bound(Proc);

    impl Bound {
        /// Whether the process got the signal. An exec gives it another version: then the
        /// next look tries again.
        pub fn signal(&self, signal: libc::c_int) -> bool {
            let Proc { pid, token } = self.0;
            let Some(now) = unique(pid).filter(|now| now.uniqueid == token) else {
                return false;
            };
            let mut audit = AuditToken { val: [0; 8] };
            audit.val[5] = pid as u32;
            audit.val[7] = now.idversion as u32;
            // SAFETY: the token is a plain value, and the kernel checks its version.
            unsafe { proc_signal_with_audittoken(&mut audit, signal) == 0 }
        }
    }

    #[cfg(all(test, feature = "integration"))]
    pub fn bind(pid: i32) -> Result<Option<Bound>> {
        Ok(of(pid).map(Bound))
    }

    /// The numbers of a group's processes at one instant, with those not collected yet.
    fn listed(group: i32) -> Result<Vec<i32>> {
        let mut pids: Vec<libc::pid_t> = vec![0; 256];
        loop {
            let size = size_of_val(pids.as_slice()) as c_int;
            // SAFETY: `pids` has room for `size` bytes, and errno is this thread's own.
            let n = unsafe {
                // 0 is an empty group and a refusal too: only errno tells them apart.
                *libc::__error() = 0;
                proc_listpgrppids(group, pids.as_mut_ptr().cast(), size)
            };
            if n <= 0 {
                let e = std::io::Error::last_os_error();
                return match e.raw_os_error() {
                    Some(0 | libc::ESRCH) => Ok(Vec::new()),
                    _ => Err(e.into()),
                };
            }
            // A full buffer may lack some.
            if (n as usize) < pids.len() {
                pids.truncate(n as usize);
                return Ok(pids);
            }
            pids.resize(pids.len() * 2, 0);
        }
    }

    fn see(group: i32) -> Result<Now> {
        let pids = listed(group)?;
        let look_all = || -> Vec<Member> {
            let looked = pids.iter().filter_map(|pid| look(*pid));
            let here = looked.filter(|(of, _)| *of == group);
            here.map(|(_, member)| member).collect()
        };
        let procs = |seen: Vec<Member>| -> BTreeSet<Proc> {
            seen.into_iter().map(|member| member.proc).collect()
        };
        // Each look is at one process at a time, and the number can go to another group
        // between two of them. Who is there before and after holds it.
        let before = procs(look_all());
        let live = look_all();
        let after = procs(look_all());
        let steady = before.intersection(&after).copied().collect();
        let gone = live.is_empty() && {
            // One that was listed can have started another before it ended. What had ended
            // before the second list has not, so a list of these alone is the proof.
            let ended: BTreeSet<i32> = pids.iter().copied().filter(|pid| zombie(*pid)).collect();
            listed(group)?.iter().all(|pid| ended.contains(pid))
        };
        Ok(Now { live, steady, gone })
    }

    /// The live processes of the run, never this one: the holders of the lock's file, and
    /// what is in their groups.
    pub fn members(
        path: &Path,
        _file: &File,
        _run: Option<&str>,
        groups: &mut Groups,
    ) -> Result<Found> {
        let first: Vec<_> = holders(path)?
            .into_iter()
            .map(|(pid, group)| (group, of(pid)))
            .collect();
        // SAFETY: getpgrp(2) reads and writes no memory.
        let own = unsafe { libc::getpgrp() };
        // Cap leads a group of its own.
        let apart = |group: i32| group > 1 && group != own;
        for (group, _) in first.iter().filter(|(group, _)| apart(*group)) {
            // Also of a holder that ended meanwhile.
            groups.hold(*group, None);
        }
        let mut found = Found::new();
        if !first.is_empty() {
            // The same process before and after a list that has it: it is the holder.
            let again = holders(path)?;
            for (group, p) in first {
                let Some(p) =
                    p.filter(|p| again.contains(&(p.pid, group)) && of(p.pid) == Some(*p))
                else {
                    continue;
                };
                found.insert(p, Bound(p));
                if apart(group) {
                    groups.hold(group, Some(p));
                }
            }
        }
        found.extend(groups.proven(see)?.into_iter().map(|p| (p, Bound(p))));
        Ok(found)
    }

    /// Each holder of the lock's file with its group.
    fn holders(path: &Path) -> Result<Vec<(i32, i32)>> {
        let list = |program: &str| {
            std::process::Command::new(program)
                .args(["-g", "-F", "pg", "--"])
                .arg(path)
                .stdin(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .output()
        };
        // lsof exits 1 when nothing matches.
        let out = list("/usr/sbin/lsof").or_else(|_| list("lsof"))?;
        let me = std::process::id() as i32;
        let mut found = Vec::new();
        let mut pid = None;
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            if let Some(n) = line.strip_prefix('p') {
                pid = n.parse::<i32>().ok().filter(|pid| *pid != me && *pid > 1);
            } else if let Some(n) = line.strip_prefix('g')
                && let (Some(pid), Ok(group)) = (pid, n.parse())
            {
                found.push((pid, group));
            }
        }
        Ok(found)
    }
}

#[cfg(test)]
mod left {
    use super::*;

    fn p(pid: i32, token: u64) -> Proc {
        Proc { pid, token }
    }

    /// The live processes of a group as (number, token, the parent's token), all of them
    /// there before and after.
    fn now(live: &[(i32, u64, u64)]) -> Now {
        let of = |(pid, token, parent): &(i32, u64, u64)| Member {
            proc: p(*pid, *token),
            parent: *parent,
        };
        let live: Vec<Member> = live.iter().map(of).collect();
        Now {
            steady: live.iter().map(|m| m.proc).collect(),
            live,
            gone: false,
        }
    }

    #[test]
    fn a_group_is_the_run_s_for_as_long_as_a_process_of_the_run_is_in_it() {
        let mut groups = Groups::default();
        groups.hold(10, Some(p(10, 5)));
        let look = |groups: &mut Groups, live: &[_]| groups.proven(|_| Ok(now(live))).unwrap();
        // The holder's child closed the lock. It is known from here on.
        let found = look(&mut groups, &[(10, 5, 1), (11, 6, 5)]);
        assert_eq!(found, [p(10, 5), p(11, 6)]);
        // The holder is gone, and so is the child, which started another one.
        assert_eq!(look(&mut groups, &[(12, 7, 6)]), [p(12, 7)]);
        // Only processes that nobody knows: no signal, and the run is not gone.
        assert!(look(&mut groups, &[(13, 9, 8)]).is_empty());
        assert_eq!(groups.0.len(), 1);
        // None was seen alive, which is no proof.
        assert!(look(&mut groups, &[]).is_empty());
        assert_eq!(groups.0.len(), 1);
        let mut ended = groups.clone();
        let gone = ended.proven(|_| {
            Ok(Now {
                gone: true,
                ..now(&[])
            })
        });
        assert!(gone.unwrap().is_empty() && ended.0.is_empty());
        // A younger leader has the number now, so the run's group is gone.
        assert!(look(&mut groups, &[(10, 20, 1)]).is_empty());
        assert!(groups.0.is_empty());
    }

    #[test]
    fn a_group_that_got_the_number_during_a_look_is_not_the_run_s() {
        let mut groups = Groups::default();
        groups.hold(10, Some(p(11, 6)));
        // The child 11 is seen and ends. Then 10 leads a new group and is seen too.
        let mut both = now(&[(11, 6, 5), (10, 20, 1)]);
        both.steady.remove(&p(11, 6));
        let mut both = Some(both);
        let found = groups.proven(|_| Ok(both.take().unwrap())).unwrap();
        assert_eq!(found, [p(11, 6)]);
        assert_eq!(groups.0[&10], BTreeSet::from([p(11, 6)]));
    }

    #[test]
    fn groups_that_were_not_ended_are_there_for_the_next_try_of_this_boot() {
        let dir = tempfile::tempdir().unwrap();
        let env = [("XDG_STATE_HOME".into(), dir.path().into())].into();
        let runs = RunLock::new(&env, "host-a=demo=12").unwrap();
        assert_eq!(runs.load().unwrap(), Groups::default());
        let mut groups = Groups::default();
        groups.hold(10, Some(p(10, 5)));
        groups.hold(20, None);
        runs.keep(&groups).unwrap();
        assert_eq!(runs.load().unwrap(), groups);
        let boot = "another".into();
        let old = serde_json::to_vec(&Kept { boot, groups }).unwrap();
        std::fs::write(runs.kept(), old).unwrap();
        assert_eq!(runs.load().unwrap(), Groups::default());
        runs.keep(&Groups::default()).unwrap();
        assert!(!runs.kept().exists());
    }
}

// Without `/proc`, settling starts lsof.
crate::integration_items!("src_run_lock.rs");
