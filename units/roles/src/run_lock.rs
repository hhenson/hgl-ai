//! The lock that a capped run inherits, and the end of a run that outlived its role
//! (hgl-ai#2989). v2's agent held the turn lock this way (`crates/bridge/src/lock.rs`).
//!
//! The role gives its lock to the run at launch and keeps no copy. The lock is held
//! until the last holder exits or closes it. Before tree or git touches the checkout,
//! the claimant also checks for children that closed their copy.
use crate::{
    Env,
    limits::{Limits, RUN_GRACE, RUN_KILL_WAIT, RUN_POLL_MS},
};
use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{File, TryLockError},
    io::{Read as _, Seek as _, Write as _},
    os::fd::AsRawFd as _,
    path::PathBuf,
    time::Duration,
};
use tokio::time::{Instant, sleep};

#[cfg(target_os = "linux")]
mod mark;
#[cfg(target_os = "macos")]
mod registration;
#[cfg(target_os = "linux")]
mod snapshot;
#[cfg(target_os = "linux")]
mod ties;

/// Names the run in its environment, for a child that closed the lock (Linux).
const RUN_ENV: &str = "HGL_AI_RUN";

pub struct RunLock {
    path: PathBuf,
    env: Env,
}

/// The lock, held by this role: no process of an earlier run is left.
pub struct Idle(File, PathBuf);

/// The lock of a run that goes on.
pub struct Given {
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    path: PathBuf,
}

/// One process. Its number alone can be another one's by the time it is signalled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct Proc {
    pid: i32,
    /// What no later process with the number has: when it started (Linux), its unique ID,
    /// which only rises until the next boot (macOS).
    token: u64,
}

/// What is left of a run, each with what binds a signal to that process alone.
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
#[derive(Serialize, Deserialize)]
struct Kept {
    /// Numbers and tokens hold for one boot.
    boot: String,
    groups: Groups,
}

/// The file has all of `text` or stays as it was.
fn replace(file: &std::path::Path, text: &[u8]) -> Result<()> {
    let dir = file.parent().context("no state directory")?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(text)?;
    tmp.persist(file)?;
    Ok(())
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
        replace(&file, &serde_json::to_vec(&kept)?)
    }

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
        (&file).take(64).read_to_string(&mut marker)?;
        #[cfg(target_os = "linux")]
        let marker = if marker.is_empty() {
            marker
        } else {
            snapshot::read(&self.path, &marker)?
        };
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
        // While the ID is present a retry still needs the snapshot to exclude
        // older processes. An empty lock makes a leftover snapshot harmless.
        file.set_len(0)?;
        #[cfg(target_os = "linux")]
        snapshot::clear(&self.path)?;
        file.rewind()?;
        Ok(Idle(file, self.path.clone()))
    }
}

impl Idle {
    /// Hand the lock to the command's process. Drop `cmd` once it is spawned: until then
    /// this role holds the lock too.
    pub fn give(self, cmd: &mut tokio::process::Command) -> Result<Given> {
        let Self(mut file, path) = self;
        let run = uuid::Uuid::new_v4().simple().to_string();
        #[cfg(target_os = "linux")]
        {
            let mut since = crate::turn::open_lock(&path.with_extension("since"))?;
            since.set_len(0)?;
            since.write_all(snapshot::encode(&run)?.as_bytes())?;
            let mark = mark::of(&run).context("no mark for the run")?;
            // SAFETY: the hook only sets a limit of the new process.
            unsafe { cmd.pre_exec(mark::set(mark)?) };
        }
        #[cfg(target_os = "macos")]
        registration::prepare(&path, cmd)?;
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
        Ok(Given { path })
    }
}

impl Given {
    /// Wait until the adaptor runs below `cap`, and record the processes of the run. Only
    /// then may the adaptor get its prompt: a recovery knows it from there on, also where
    /// the role and cap are gone, and before it nothing has a task to write for. False
    /// where cap `ended` first.
    #[cfg(target_os = "linux")]
    pub async fn recorded(
        &self,
        cap: i32,
        adaptor: &str,
        poll: Duration,
        ended: &std::cell::Cell<bool>,
    ) -> Result<bool> {
        /// Looks that may fail in a row, and those for an adaptor whose program has another
        /// name than its command.
        const TRIES: u32 = 20;
        let (mut failed, mut unnamed) = (0, 0);
        let mut wait = poll;
        while !ended.get() {
            match self.look(cap, adaptor, unnamed >= TRIES) {
                Ok(ties::Begun::Adaptor(_)) => return Ok(true),
                Ok(begun) => {
                    failed = 0;
                    unnamed += u32::from(matches!(begun, ties::Begun::Session(_)));
                }
                Err(e) if failed >= TRIES => {
                    return Err(e.context("the processes of the run are not recorded"));
                }
                Err(_) => failed += 1,
            }
            // Cap can wait for memory for minutes before it starts the adaptor.
            sleep(wait).await;
            wait = (wait * 2).min(poll.max(Duration::from_secs(1)));
        }
        Ok(false)
    }

    /// [`ties::Begun::Adaptor`] once it is recorded, or with `any` the session of cap's
    /// command in its place.
    #[cfg(target_os = "linux")]
    fn look(&self, cap: i32, adaptor: &str, any: bool) -> Result<ties::Begun> {
        use ties::Begun;
        let begun = ties::begun(cap, adaptor, &|path: &std::path::Path| std::fs::read(path))?;
        let proc = match begun {
            Begun::Adaptor(proc) => proc,
            Begun::Session(proc) if any => proc,
            begun => return Ok(begun),
        };
        if self.record()?.contains_key(&proc) {
            return Ok(Begun::Adaptor(proc));
        }
        Ok(Begun::No)
    }

    /// Record which processes the run has now.
    #[cfg(target_os = "linux")]
    fn record(&self) -> Result<Found> {
        let file = crate::turn::open_lock(&self.path)?;
        let mut run = String::new();
        (&file).take(64).read_to_string(&mut run)?;
        let run = snapshot::read(&self.path, &run)?;
        imp::members(&self.path, &file, Some(&run), &mut Groups::default())
    }

    /// Cap records its groups itself (`registration.rs`).
    #[cfg(not(target_os = "linux"))]
    pub async fn recorded(
        &self,
        _cap: i32,
        _adaptor: &str,
        _poll: Duration,
        _ended: &std::cell::Cell<bool>,
    ) -> Result<bool> {
        Ok(true)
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
mod imp {
    //! `/proc` and pidfds.
    use super::{Found, Groups, Proc, RUN_ENV, mark, snapshot, ties};
    use anyhow::Result;
    use hgl_ai_kit::adaptor::proc::started;
    use std::{
        fs::File,
        os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd},
        path::Path,
    };

    /// A descriptor of one process. A later one with its number is never reached by it.
    pub struct Bound(OwnedFd);

    impl Bound {
        /// Whether the process got the signal.
        pub fn signal(&self, signal: libc::c_int) -> bool {
            self.send(signal).is_ok()
        }

        /// Whether the process is gone. One that may not be signalled is there.
        pub fn gone(&self) -> bool {
            self.send(0)
                .is_err_and(|e| e.raw_os_error() == Some(libc::ESRCH))
        }

        /// A pidfd becomes readable on exit, including before the parent reaps
        /// the zombie. Signal zero alone can still succeed in that interval.
        pub(super) fn exited(&self) -> bool {
            self.exit_notification(0)
        }

        pub(super) fn exit_notification(&self, timeout_ms: i32) -> bool {
            let mut fd = libc::pollfd {
                fd: self.0.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: fd is one initialized pollfd, borrowed for this call.
            let n = unsafe { libc::poll(&mut fd, 1, timeout_ms) };
            n == 1 && fd.revents & (libc::POLLIN | libc::POLLHUP) != 0
        }

        fn send(&self, signal: libc::c_int) -> std::io::Result<()> {
            let info = std::ptr::null::<libc::siginfo_t>();
            // SAFETY: pidfd_send_signal(2) with a null siginfo only sends the signal.
            let sent = unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    self.0.as_raw_fd(),
                    signal,
                    info,
                    0,
                )
            };
            if sent == 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        }
    }

    /// Bind to the process that has the number now, if there is one.
    pub fn bind(pid: i32) -> Result<Option<Bound>> {
        // SAFETY: pidfd_open(2) takes a number and flags, and returns a new descriptor.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        if fd < 0 {
            let e = std::io::Error::last_os_error();
            return match e.raw_os_error() {
                // Gone, or the number is a thread's now.
                Some(libc::ESRCH | libc::EINVAL) => Ok(None),
                // Never "no process of the run".
                _ => Err(e.into()),
            };
        }
        // SAFETY: the descriptor is new and owned here.
        Ok(Some(Bound(unsafe {
            OwnedFd::from_raw_fd(fd as libc::c_int)
        })))
    }

    /// The live processes of the run, never this one: those that hold the lock's file, those
    /// that carry the run's name or mark, and those that are tied to a known one.
    pub fn members(
        path: &Path,
        file: &File,
        run: Option<&str>,
        _groups: &mut Groups,
    ) -> Result<Found> {
        scan(path, file, run, started, |path| std::fs::read(path))
    }

    pub(super) fn scan(
        path: &Path,
        file: &File,
        run: Option<&str>,
        started: impl Fn(i32) -> Option<u64>,
        read: impl Fn(&Path) -> std::io::Result<Vec<u8>>,
    ) -> Result<Found> {
        use std::os::unix::fs::MetadataExt as _;
        let id = |m: std::fs::Metadata| (m.dev(), m.ino());
        let lock = id(file.metadata()?);
        let (run_id, since) = match run {
            Some(marker) => {
                let (id, since) = snapshot::decode(marker)?;
                ((!id.is_empty()).then_some(id), since)
            }
            None => (None, None),
        };
        let known = run_id.map(|id| ties::Known::load(path, id)).transpose()?;
        let mark = run_id.and_then(mark::of);
        let name = run_id.map(|id| format!("{RUN_ENV}={id}").into_bytes());
        let me = std::process::id() as i32;
        // SAFETY: geteuid only returns the effective user ID.
        let uid = unsafe { libc::geteuid() };
        let mut found = Found::new();
        let mut rest = Vec::new();
        for entry in std::fs::read_dir("/proc")? {
            let entry = entry?;
            let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse().ok()) else {
                continue;
            };
            if pid == me {
                continue;
            }
            // Bound before anything is read of it.
            let Some(bound) = bind(pid)? else {
                continue;
            };
            // The run belongs to this account.
            let foreign = || entry.metadata().is_ok_and(|m| m.uid() != uid);
            let Some(token) = started(pid) else {
                if bound.exited() || foreign() {
                    continue;
                }
                anyhow::bail!("in-use");
            };
            let proc = Proc { pid, token };
            let holds = std::fs::read_dir(entry.path().join("fd")).is_ok_and(|fds| {
                fds.flatten()
                    .any(|fd| std::fs::metadata(fd.path()).is_ok_and(|m| id(m) == lock))
            });
            if !holds && !known.as_ref().is_some_and(|known| known.has(&proc)) {
                let Some(name) = &name else { continue };
                let refused = |e: &std::io::Error| e.kind() == std::io::ErrorKind::PermissionDenied;
                let older = || {
                    let since = since.as_ref();
                    since.is_some_and(|s| snapshot::older(s, pid, token))
                };
                // Any process may read the limits. So a failure is one of this look, which
                // then proves nothing.
                let marked = match mark.map(|_| read(&entry.path().join("limits"))) {
                    None => false,
                    Some(Ok(limits)) => mark.is_some_and(|mark| mark::has(&limits, mark)),
                    Some(Err(e)) => {
                        if older() || bound.exited() || (refused(&e) && foreign()) {
                            continue;
                        }
                        return Err(anyhow::Error::new(e).context("in-use"));
                    }
                };
                if !marked {
                    // A refusal is about that process, and routine. It is no evidence, and
                    // neither is an environment without the name: only a tie tells then.
                    let failed = match read(&entry.path().join("environ")) {
                        Ok(env) if env.split(|b| *b == 0).any(|v| v == name) => {
                            if !bound.gone() {
                                found.insert(proc, bound);
                            }
                            continue;
                        }
                        Ok(_) => None,
                        Err(e) => Some(e).filter(|e| !refused(e)),
                    };
                    if older() || bound.exited() || (failed.is_none() && foreign()) {
                        continue;
                    }
                    if let Some(e) = failed {
                        return Err(anyhow::Error::new(e).context("in-use"));
                    }
                    rest.push((proc, bound));
                    continue;
                }
            }
            // Still there after the reads, so they were of the process that is bound. One that
            // no signal can reach counts too: the run is not gone then. One that has ended
            // and is not collected yet can be a known one, and writes no more.
            if !bound.gone() && !bound.exited() {
                found.insert(proc, bound);
            }
        }
        if let Some(known) = known {
            let members: Vec<Proc> = found.keys().copied().collect();
            let tied = known.extend(path, members.into_iter(), rest, &read)?;
            let live = |(_, bound): &(Proc, Bound)| !bound.gone() && !bound.exited();
            found.extend(tied.procs.into_iter().filter(live));
            // Those that are known end first. Then this one holds the checkout.
            if tied.unsure && found.is_empty() {
                anyhow::bail!("in-use");
            }
        }
        Ok(found)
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

    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_that_may_not_be_signalled_is_not_gone() {
        // The first process is another user's, unless root runs this.
        let first = imp::bind(1).unwrap().unwrap();
        assert!(!first.gone());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(start_paused = true)]
    async fn interrupted_snapshot_cleanup_leaves_no_run_to_scan_again() {
        use std::fs;
        let dir = tempfile::tempdir().unwrap();
        let env = [("XDG_STATE_HOME".into(), dir.path().into())].into();
        let runs = RunLock::new(&env, "host-a=demo=12").unwrap();
        let since = runs.path.with_extension("since");
        let saved = dir.path().join("saved");
        let record = format!("run:{}:[42,[7]]", boot().unwrap());
        fs::write(&runs.path, "run").unwrap();
        fs::write(&since, &record).unwrap();

        // Interrupt cleanup at remove_file, after the scan read the snapshot.
        let result = runs
            .settle_with(|_, _, marker, _| {
                assert_eq!(marker, Some(record.as_str()));
                if !saved.exists() {
                    fs::rename(&since, &saved)?;
                    fs::create_dir(&since)?;
                }
                Ok(Found::new())
            })
            .await;
        assert!(result.is_err());
        assert!(fs::read(&runs.path).unwrap().is_empty());

        // Recreate the state a killed role leaves between truncate and unlink.
        fs::remove_dir(&since).unwrap();
        fs::rename(&saved, &since).unwrap();
        runs.settle_with(|_, _, _, _| panic!("rescanned a completed run"))
            .await
            .unwrap();
        assert!(!since.exists());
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
