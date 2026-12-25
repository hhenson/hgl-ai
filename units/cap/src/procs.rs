//! The process table without `ps`: `/proc` on Linux, libproc on macOS.
//!
//! On macOS `/bin/ps` is setuid root, and the kernel refuses to exec a setuid binary from
//! any sandboxed process, so `ps` fails inside a Seatbelt profile (hgl-ai#407). libproc
//! works there and lists what the profile lets the caller see. Other systems have no
//! process list.
//!
//! [`Process`] is a handle bound to one process, not to its pid: a pidfd on Linux, the
//! pid version and unique id on macOS (signals go through an audit token). What it reads and the signals it sends
//! reach that process only, never a later one that got the same pid.

#[cfg(target_os = "macos")]
pub mod macos;

use std::ffi::OsString;
use std::io;
use std::path::PathBuf;

/// One process as the cap and the bridge need it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Proc {
    pub pid: u32,
    pub ppid: u32,
    pub pgid: u32,
    /// Exited and not yet reaped.
    pub zombie: bool,
    /// Resident bytes; 0 where they cannot be read (a zombie, another user's process).
    pub rss: u64,
}

/// Every process visible to this one. An error proves nothing about any process: neither
/// that one is gone nor that one is there.
pub fn list() -> io::Result<Vec<Proc>> {
    let found = imp::pids()?.into_iter().filter_map(imp::get).collect();
    #[cfg(target_os = "macos")]
    let found = with_self(found, std::process::id())?;
    Ok(found)
}

/// `found`, if this process is in it. The single-user Seatbelt rules let a confined
/// process list the pids and read none of them, itself included (hgl-ai#5423): that is
/// a list that failed, not an empty one.
#[cfg(any(target_os = "macos", test))]
fn with_self(found: Vec<Proc>, me: u32) -> io::Result<Vec<Proc>> {
    if found.iter().any(|p| p.pid == me) {
        return Ok(found);
    }
    Err(io::Error::other(
        "cannot list processes: this process cannot read its own entry",
    ))
}

/// Bound on the macOS pid list: far above `kern.maxproc`.
#[cfg(any(target_os = "macos", test))]
const MAX_PIDS: usize = 1 << 20;

/// The pids that `call` lists, as `proc_listallpids` does: it fills the buffer and returns
/// how many it wrote, or for an empty buffer how many there are. The caller itself is
/// always there, so 0 is a failure too: libproc returns it when the kernel refuses.
#[cfg(any(target_os = "macos", test))]
fn read_pids(mut call: impl FnMut(&mut [libc::pid_t]) -> libc::c_int) -> io::Result<Vec<u32>> {
    let mut count = |buf: &mut [libc::pid_t]| match usize::try_from(call(buf)) {
        Ok(n) if n > 0 => Ok(n),
        _ => {
            let e = io::Error::last_os_error();
            Err(io::Error::other(format!("cannot list processes: {e}")))
        }
    };
    // Room for processes started between the two calls; a full buffer is retried.
    let mut cap = (count(&mut [])? + 64).min(MAX_PIDS);
    loop {
        let mut buf = vec![0; cap];
        let got = count(&mut buf)?;
        if got < cap {
            buf.truncate(got);
            return Ok(buf
                .into_iter()
                .filter_map(|p| u32::try_from(p).ok())
                .filter(|p| *p > 0)
                .collect());
        }
        if cap == MAX_PIDS {
            return Err(io::Error::other("cannot list processes: too many"));
        }
        cap = (cap * 2).min(MAX_PIDS);
    }
}

/// One process, if it exists and is visible here (a zombie included). Every field comes
/// from one read of one process.
pub fn get(pid: u32) -> Option<Proc> {
    imp::get(pid)
}

/// What a process runs, read through a [`Process`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    /// The executable, symlinks resolved. On Linux it ends in ` (deleted)` once the file
    /// was replaced.
    pub exe: PathBuf,
    /// The argument vector, `argv[0]` first.
    pub args: Vec<OsString>,
}

/// The processes that have had a signal, so that a repeated sweep reaches new ones only.
/// Each is named by its pid and [`Process::start_token`]: a reused pid is a new process.
#[cfg(any(target_os = "macos", test))]
#[derive(Default)]
pub(crate) struct SentOnce(std::collections::HashSet<(u32, Option<u64>)>);

#[cfg(any(target_os = "macos", test))]
impl SentOnce {
    /// Call `send` unless this process has had the signal. A failed send is tried again.
    pub(crate) fn send(&mut self, pid: u32, token: Option<u64>, send: impl FnOnce() -> bool) {
        if !self.0.contains(&(pid, token)) && send() {
            self.0.insert((pid, token));
        }
    }
}

/// A handle on one process; see the module documentation.
pub struct Process {
    pid: u32,
    handle: imp::Handle,
}

impl Process {
    /// Bind to the process that has `pid` now. Fails when there is none, when it is not
    /// this user's, or where the system offers no handle (Linux before 5.3).
    pub fn open(pid: u32) -> io::Result<Process> {
        if pid <= 1 || i32::try_from(pid).is_err() {
            return Err(io::Error::from_raw_os_error(libc::ESRCH));
        }
        Ok(Process {
            pid,
            handle: imp::Handle::open(pid)?,
        })
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// The executable and arguments of this process. `ESRCH` when it exited or its pid
    /// moved to another process while they were read.
    pub fn identity(&self) -> io::Result<Identity> {
        let id = imp::identity(self.pid)?;
        self.handle.still(self.pid)?;
        Ok(id)
    }

    /// Send `sig` to this process. `ESRCH` when it is gone, even if its pid was reused.
    pub fn signal(&self, sig: libc::c_int) -> io::Result<()> {
        self.handle.signal(sig)
    }

    /// The session this process is in. `ESRCH` when it exited or its pid moved to another
    /// process while it was read.
    pub fn session(&self) -> io::Result<u32> {
        let p = libc::pid_t::try_from(self.pid)
            .map_err(|_| io::Error::from_raw_os_error(libc::ESRCH))?;
        // SAFETY: getsid has no memory-safety preconditions.
        let sid = unsafe { libc::getsid(p) };
        if sid < 0 {
            return Err(io::Error::last_os_error());
        }
        self.handle.still(self.pid)?;
        u32::try_from(sid).map_err(|_| io::Error::from_raw_os_error(libc::ESRCH))
    }

    /// A number fixed for this process's life that a later process with its pid does not
    /// share: its start time in clock ticks since boot (Linux), its unique id (macOS).
    /// `ESRCH` when it exited or its pid moved to another process while it was read.
    pub fn start_token(&self) -> io::Result<u64> {
        let token = imp::start_token(self.pid)?;
        self.handle.still(self.pid)?;
        Ok(token)
    }

    /// Whether this process's environment, as it was at its exec, has `key=value`.
    /// macOS withholds another process's environment from a caller that is not root:
    /// there this is `false` for every process but this one. `ESRCH`
    /// when it exited or its pid moved to another process while it was read.
    pub fn carries(&self, key: &str, value: &str) -> io::Result<bool> {
        let want = format!("{key}={value}");
        let found = imp::environ(self.pid)?
            .iter()
            .any(|e| e.as_encoded_bytes() == want.as_bytes());
        self.handle.still(self.pid)?;
        Ok(found)
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use super::{Identity, Proc};
    use std::ffi::OsString;
    use std::io;
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
    use std::os::unix::ffi::OsStringExt as _;

    /// Bound on `/proc/<pid>/cmdline`.
    const ARGS_READ: u64 = 1 << 20;

    pub fn pids() -> io::Result<Vec<u32>> {
        let mut pids = Vec::new();
        for entry in std::fs::read_dir("/proc")? {
            pids.extend(
                entry?
                    .file_name()
                    .to_str()
                    .and_then(|n| n.parse::<u32>().ok()),
            );
        }
        Ok(pids)
    }

    pub fn get(pid: u32) -> Option<Proc> {
        // SAFETY: sysconf has no preconditions.
        let page = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).unwrap_or(4096);
        let stat = crate::read_limited(format!("/proc/{pid}/stat"), crate::SMALL_READ).ok()?;
        parse_stat(pid, &stat, page)
    }

    /// One `/proc/<pid>/stat` line; `page` is the page size that converts its RSS pages.
    pub(super) fn parse_stat(pid: u32, stat: &str, page: u64) -> Option<Proc> {
        // Fields after the command name, which is in parentheses and may hold spaces.
        let rest = &stat[stat.rfind(')')? + 1..];
        let f: Vec<&str> = rest.split_whitespace().collect();
        let state = f.first()?;
        Some(Proc {
            pid,
            ppid: f.get(1)?.parse().ok()?,
            pgid: f.get(2)?.parse().ok()?,
            zombie: *state == "Z" || *state == "X",
            rss: f.get(21)?.parse::<u64>().ok()? * page,
        })
    }

    pub fn identity(pid: u32) -> io::Result<Identity> {
        use std::io::Read as _;
        let exe = std::fs::read_link(format!("/proc/{pid}/exe"))?;
        let mut raw = Vec::new();
        std::fs::File::open(format!("/proc/{pid}/cmdline"))?
            .take(ARGS_READ)
            .read_to_end(&mut raw)?;
        if raw.last() == Some(&0) {
            raw.pop();
        }
        let args = if raw.is_empty() {
            Vec::new()
        } else {
            raw.split(|b| *b == 0)
                .map(|a| OsString::from_vec(a.to_vec()))
                .collect()
        };
        Ok(Identity { exe, args })
    }

    pub fn start_token(pid: u32) -> io::Result<u64> {
        let bad = || io::Error::from_raw_os_error(libc::ESRCH);
        let stat = crate::read_limited(format!("/proc/{pid}/stat"), crate::SMALL_READ)?;
        let rest = &stat[stat.rfind(')').ok_or_else(bad)? + 1..];
        // Field 22, `starttime`: the 20th after the command name.
        rest.split_whitespace()
            .nth(19)
            .and_then(|t| t.parse().ok())
            .ok_or_else(bad)
    }

    pub fn environ(pid: u32) -> io::Result<Vec<OsString>> {
        use std::io::Read as _;
        let mut raw = Vec::new();
        std::fs::File::open(format!("/proc/{pid}/environ"))?
            .take(ARGS_READ)
            .read_to_end(&mut raw)?;
        Ok(raw
            .split(|b| *b == 0)
            .filter(|e| !e.is_empty())
            .map(|e| OsString::from_vec(e.to_vec()))
            .collect())
    }

    /// A pidfd.
    pub struct Handle(OwnedFd);

    impl Handle {
        pub fn open(pid: u32) -> io::Result<Handle> {
            // SAFETY: pidfd_open takes a pid and flags and returns a new descriptor.
            let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: the descriptor is new and owned here.
            Ok(Handle(unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) }))
        }

        /// The process is still there (a zombie counts), so its pid was not reused.
        pub fn still(&self, _pid: u32) -> io::Result<()> {
            self.signal(0)
        }

        pub fn signal(&self, sig: libc::c_int) -> io::Result<()> {
            // SAFETY: pidfd_send_signal with a null siginfo only sends `sig`.
            let r = unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    self.0.as_raw_fd(),
                    sig,
                    std::ptr::null::<libc::siginfo_t>(),
                    0,
                )
            };
            if r == 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::{Identity, Proc};
    use std::ffi::{OsStr, OsString, c_int};
    use std::io;
    use std::os::unix::ffi::OsStrExt as _;
    use std::path::PathBuf;

    /// Bound on a process's argument area (`kern.argmax` is 1 MiB).
    const MAX_ARGS: usize = 4 << 20;

    pub fn pids() -> io::Result<Vec<u32>> {
        super::read_pids(|buf| {
            let bytes = c_int::try_from(size_of_val(buf)).unwrap_or(c_int::MAX);
            let at = if buf.is_empty() {
                std::ptr::null_mut()
            } else {
                buf.as_mut_ptr().cast()
            };
            // SAFETY: buf holds `bytes` bytes and the call writes at most that many; a
            // null buffer asks for the count only.
            unsafe { libc::proc_listallpids(at, bytes) }
        })
    }

    pub fn get(pid: u32) -> Option<Proc> {
        let p = c_int::try_from(pid).ok()?;
        // One call for a live process: its BSD fields and memory come from the same
        // process, never from a later one with the same pid.
        if let Some(all) = pidinfo::<libc::proc_taskallinfo>(p, libc::PROC_PIDTASKALLINFO, 0)
            && all.pbsd.pbi_pid == pid
        {
            return Some(proc(&all.pbsd, all.ptinfo.pti_resident_size));
        }
        // A zombie, or a process whose task this user may not read: no memory figure. A
        // nonzero argument makes `PROC_PIDTBSDINFO` answer for a zombie (with 0 it fails
        // with ESRCH).
        let bsd: libc::proc_bsdinfo = pidinfo(p, libc::PROC_PIDTBSDINFO, 1)?;
        (bsd.pbi_pid == pid).then(|| proc(&bsd, 0))
    }

    // A zombie has no task and may no longer answer the generation query.
    pub(super) fn zombie_birth(pid: u32) -> Option<(u64, u64)> {
        let b: libc::proc_bsdinfo = pidinfo(pid as c_int, libc::PROC_PIDTBSDINFO, 1)?;
        (b.pbi_pid == pid && b.pbi_status == libc::SZOMB)
            .then_some((b.pbi_start_tvsec, b.pbi_start_tvusec))
    }

    fn proc(bsd: &libc::proc_bsdinfo, rss: u64) -> Proc {
        let zombie = bsd.pbi_status == libc::SZOMB;
        Proc {
            pid: bsd.pbi_pid,
            ppid: bsd.pbi_ppid,
            pgid: bsd.pbi_pgid,
            zombie,
            rss: if zombie { 0 } else { rss },
        }
    }

    fn pidinfo<T>(pid: c_int, flavor: c_int, arg: u64) -> Option<T> {
        let size = c_int::try_from(size_of::<T>()).ok()?;
        let mut v = std::mem::MaybeUninit::<T>::zeroed();
        // SAFETY: v has room for `size` bytes, and T is one of libc's plain C structs for
        // `flavor`, valid for any bytes.
        let n = unsafe { libc::proc_pidinfo(pid, flavor, arg, v.as_mut_ptr().cast(), size) };
        // SAFETY: the call filled the whole struct (or it was zeroed, a valid value).
        (n == size).then(|| unsafe { v.assume_init() })
    }

    pub fn identity(pid: u32) -> io::Result<Identity> {
        let p = c_int::try_from(pid).map_err(|_| io::Error::from_raw_os_error(libc::ESRCH))?;
        let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        let len = u32::try_from(buf.len()).unwrap_or(u32::MAX);
        // SAFETY: buf holds `len` bytes; the call writes at most that many.
        let n = unsafe { libc::proc_pidpath(p, buf.as_mut_ptr().cast(), len) };
        let n = usize::try_from(n)
            .ok()
            .filter(|n| *n > 0)
            .ok_or_else(io::Error::last_os_error)?;
        buf.truncate(n.min(buf.len()));
        let exe = PathBuf::from(OsStr::from_bytes(&buf));
        Ok(Identity {
            exe,
            args: procargs(p)?.0,
        })
    }

    pub fn environ(pid: u32) -> io::Result<Vec<OsString>> {
        let p = c_int::try_from(pid).map_err(|_| io::Error::from_raw_os_error(libc::ESRCH))?;
        Ok(procargs(p)?.1)
    }

    pub fn start_token(pid: u32) -> io::Result<u64> {
        Ok(generation(pid)?.1)
    }

    /// `KERN_PROCARGS2`: `argc`, the exec path, NUL padding, then `argc` NUL-terminated
    /// arguments, then the environment's strings up to an empty one.
    fn procargs(pid: c_int) -> io::Result<(Vec<OsString>, Vec<OsString>)> {
        let mut max: c_int = 0;
        let mut size = size_of::<c_int>();
        let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
        // SAFETY: mib names an int, and `max` is one.
        let r = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                2,
                (&raw mut max).cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if r != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut size = usize::try_from(max).unwrap_or(0).clamp(4096, MAX_ARGS);
        let mut buf = vec![0u8; size];
        let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
        // SAFETY: buf holds `size` bytes; sysctl writes at most that many and sets `size`.
        let r = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                buf.as_mut_ptr().cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if r != 0 {
            return Err(io::Error::last_os_error());
        }
        buf.truncate(size.min(buf.len()));
        let bad = || io::Error::from(io::ErrorKind::InvalidData);
        let argc = buf
            .get(..4)
            .and_then(|b| b.try_into().ok())
            .map(i32::from_ne_bytes)
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(bad)?;
        let rest = &buf[4..];
        // Skip the exec path, then the padding after it.
        let after_path = rest.iter().position(|b| *b == 0).ok_or_else(bad)?;
        let start = rest[after_path..]
            .iter()
            .position(|b| *b != 0)
            .map_or(rest.len(), |i| after_path + i);
        let mut strings = rest[start..].split(|b| *b == 0);
        let args: Vec<OsString> = strings
            .by_ref()
            .take(argc)
            .map(|a| OsStr::from_bytes(a).to_os_string())
            .collect();
        if args.len() < argc {
            return Err(bad());
        }
        let env = strings
            .take_while(|e| !e.is_empty())
            .map(|e| OsStr::from_bytes(e).to_os_string())
            .collect();
        Ok((args, env))
    }

    /// `audit_token_t`: `val[5]` is the pid, `val[7]` the pid version, which a reused pid
    /// does not share.
    #[repr(C)]
    struct AuditToken {
        val: [u32; 8],
    }

    /// `PROC_PIDUNIQIDENTIFIERINFO` and its `struct proc_uniqidentifierinfo`, from xnu's
    /// `bsd/sys/proc_info.h` (not in the SDK headers). It answers inside a Seatbelt profile
    /// for the caller's own children, where `task_name_for_pid` is refused.
    const PROC_PIDUNIQIDENTIFIERINFO: c_int = 17;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct UniqIdentifierInfo {
        uuid: [u8; 16],
        uniqueid: u64,
        puniqueid: u64,
        idversion: i32,
        orig_ppidversion: i32,
        reserve2: u64,
        reserve3: u64,
    }

    unsafe extern "C" {
        /// libproc; returns 0 or an errno value. The kernel signals the process with the
        /// token's pid only while that pid's version is the token's.
        fn proc_signal_with_audittoken(token: *mut AuditToken, sig: c_int) -> c_int;
    }

    /// The pid version and the 64-bit unique id of the process at `pid` now.
    fn generation(pid: u32) -> io::Result<(i32, u64)> {
        let p = c_int::try_from(pid).map_err(|_| io::Error::from_raw_os_error(libc::ESRCH))?;
        let u: UniqIdentifierInfo = pidinfo(p, PROC_PIDUNIQIDENTIFIERINFO, 0)
            .ok_or_else(|| io::Error::from_raw_os_error(libc::ESRCH))?;
        Ok((u.idversion, u.uniqueid))
    }

    /// A process's pid version and unique id.
    pub struct Handle {
        pid: u32,
        idversion: i32,
        uniqueid: u64,
    }

    impl Handle {
        pub fn open(pid: u32) -> io::Result<Handle> {
            let (idversion, uniqueid) = generation(pid)?;
            Ok(Handle {
                pid,
                idversion,
                uniqueid,
            })
        }

        /// The pid still belongs to this process.
        pub fn still(&self, pid: u32) -> io::Result<()> {
            if pid == self.pid && generation(pid)? == (self.idversion, self.uniqueid) {
                Ok(())
            } else {
                Err(io::Error::from_raw_os_error(libc::ESRCH))
            }
        }

        pub fn signal(&self, sig: c_int) -> io::Result<()> {
            let mut t = AuditToken { val: [0; 8] };
            t.val[5] = self.pid;
            t.val[7] = self.idversion as u32;
            // SAFETY: t is a plain token; the kernel checks its pid version.
            match unsafe { proc_signal_with_audittoken(&mut t, sig) } {
                0 => Ok(()),
                e => Err(io::Error::from_raw_os_error(e)),
            }
        }

        /// The handle a process would hold that had this pid before (a reused pid).
        #[cfg(all(test, feature = "integration"))]
        pub fn older(&self) -> Handle {
            Handle {
                pid: self.pid,
                idversion: self.idversion.wrapping_sub(1),
                uniqueid: self.uniqueid.wrapping_sub(1),
            }
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod imp {
    use super::{Identity, Proc};
    use std::io;

    fn none() -> io::Error {
        io::Error::from(io::ErrorKind::Unsupported)
    }
    pub fn pids() -> io::Result<Vec<u32>> {
        Err(none())
    }
    pub fn get(_pid: u32) -> Option<Proc> {
        None
    }
    pub fn identity(_pid: u32) -> io::Result<Identity> {
        Err(none())
    }
    pub fn environ(_pid: u32) -> io::Result<Vec<std::ffi::OsString>> {
        Err(none())
    }
    pub fn start_token(_pid: u32) -> io::Result<u64> {
        Err(none())
    }
    pub struct Handle;
    impl Handle {
        pub fn open(_pid: u32) -> io::Result<Handle> {
            Err(none())
        }
        pub fn still(&self, _pid: u32) -> io::Result<()> {
            Err(none())
        }
        pub fn signal(&self, _sig: libc::c_int) -> io::Result<()> {
            Err(none())
        }
    }
}

#[cfg(test)]
mod pid_list {
    use super::*;

    /// [`read_pids`] over scripted answers: the return value, and the pids written. The
    /// sizes of the buffers it offered come with the result.
    fn read(script: &[(libc::c_int, &[libc::pid_t])]) -> (io::Result<Vec<u32>>, Vec<usize>) {
        let mut sizes = Vec::new();
        let list = read_pids(|buf| {
            let (n, pids) = script[sizes.len()];
            sizes.push(buf.len());
            buf[..pids.len()].copy_from_slice(pids);
            n
        });
        (list, sizes)
    }

    #[test]
    fn a_failure_of_either_call_is_an_error() {
        for failed in [-1, 0] {
            assert!(read(&[(failed, &[])]).0.is_err());
            let (list, sizes) = read(&[(2, &[]), (failed, &[])]);
            assert!(list.is_err());
            assert_eq!(sizes, [0, 66]);
        }
    }

    #[test]
    fn a_list_holds_the_live_pids_and_not_the_absent() {
        let (list, _) = read(&[(3, &[]), (3, &[0, 41, 42])]);
        assert_eq!(list.unwrap(), [41, 42]);
    }

    #[test]
    fn a_list_without_this_process_is_an_error() {
        let proc = |pid| Proc {
            pid,
            ppid: 1,
            pgid: pid,
            zombie: false,
            rss: 1,
        };
        assert!(with_self(Vec::new(), 42).is_err());
        assert!(with_self(vec![proc(41)], 42).is_err());
        assert_eq!(with_self(vec![proc(41), proc(42)], 42).unwrap().len(), 2);
    }

    #[test]
    fn a_full_buffer_is_read_again_and_never_passes_for_a_whole_list() {
        let (list, sizes) = read(&[(1, &[]), (65, &[]), (1, &[42])]);
        assert_eq!(list.unwrap(), [42]);
        assert_eq!(sizes, [0, 65, 130]);
        let full = libc::c_int::try_from(MAX_PIDS).unwrap();
        assert!(read(&[(full, &[]), (full, &[])]).0.is_err());
    }
}

// The live process table is read in `integration`.
#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn each_process_gets_a_repeated_signal_once() {
        let mut sent = SentOnce::default();
        let mut got = Vec::new();
        // The leader (its pid is held, so it needs no token) and one worker; then a later
        // worker; then the first worker's pid on a new process.
        for sweep in [
            vec![(10, None), (11, Some(1))],
            vec![(10, None), (11, Some(1)), (12, Some(2))],
            vec![(10, None), (11, Some(3)), (12, Some(2))],
        ] {
            for (pid, token) in sweep {
                sent.send(pid, token, || {
                    got.push((pid, token));
                    true
                });
            }
        }
        let want = [(10, None), (11, Some(1)), (12, Some(2)), (11, Some(3))];
        assert_eq!(got, want);
        let mut tries = 0;
        for delivered in [false, true, true] {
            sent.send(13, Some(4), || {
                tries += 1;
                delivered
            });
        }
        assert_eq!(tries, 2, "a failed send is tried again");
    }

    /// RSS is field 24 of `/proc/<pid>/stat`, in pages, after a command name that may hold
    /// spaces and parentheses.
    #[test]
    fn stat_rss_is_pages_times_the_page_size() {
        let stat = "42 (a) b (c)) S 7 9 9 0 -1 4194560 100 0 0 0 1 2 0 0 20 0 1 0 5 1000 25 \
                    18446744073709551615 0 0 0 0 0 0 0 0 0 0 0 0 17 0 0 0 0 0 0";
        let p = imp::parse_stat(42, stat, 4096).unwrap();
        let want = Proc {
            pid: 42,
            ppid: 7,
            pgid: 9,
            zombie: false,
            rss: 25 * 4096,
        };
        assert_eq!(p, want);
        let z = imp::parse_stat(42, &stat.replace(") S 7", ") Z 7"), 16384).unwrap();
        assert!(z.zombie && z.rss == 25 * 16384);
    }
}

/// Real child processes and the live process table: the path-gated tier (hgl-ai#305),
/// `--features integration`.
#[cfg(all(test, feature = "integration"))]
mod integration {
    use super::*;
    use std::os::unix::process::CommandExt as _;

    /// `/bin/sh -c SCRIPT ARGS...`, the arguments as `$0`, `$1`, ...
    const SCRIPT: &str = "echo ready; read x";
    const ARGS: [&str; 2] = ["hgl ai (probe)", ""];

    #[test]
    fn this_process_and_its_parent_are_listed() {
        let me = std::process::id();
        let ppid = std::os::unix::process::parent_id();
        let all = list().unwrap();
        let mine = all.iter().find(|p| p.pid == me).expect("listed");
        assert_eq!(mine.ppid, ppid);
        // SAFETY: getpgrp has no preconditions.
        assert_eq!(i64::from(mine.pgid), i64::from(unsafe { libc::getpgrp() }));
        assert!(!mine.zombie);
        // Linux documents the `/proc/<pid>/stat` RSS as inaccurate: a thread's recent page
        // faults are not counted in it until they are folded in, so it can read 0 for a
        // live process (hgl-ai#1414). Its parsing is checked on a fixed line in `tests`.
        #[cfg(target_os = "macos")]
        assert!(mine.rss > 0);
        assert_eq!(get(me).map(|p| p.ppid), Some(ppid));
        let id = Process::open(me).unwrap().identity().unwrap();
        assert_eq!(
            id.exe.file_name(),
            std::env::current_exe().unwrap().file_name()
        );
        assert_eq!(id.args, std::env::args_os().collect::<Vec<_>>());
        let me = Process::open(me).unwrap();
        // SAFETY: getsid(0) has no preconditions.
        assert_eq!(
            i64::from(me.session().unwrap()),
            i64::from(unsafe { libc::getsid(0) })
        );
    }

    #[test]
    fn no_such_pid() {
        // Above any pid the kernels hand out.
        assert_eq!(get(i32::MAX as u32), None);
        assert_eq!(get(u32::MAX), None);
        for pid in [0, 1, i32::MAX as u32, u32::MAX] {
            assert!(Process::open(pid).is_err(), "{pid}");
        }
    }

    /// A shell that has printed `ready` and waits on its stdin. The line proves the shell
    /// executed its first command, so its argument list is populated. It does not guarantee
    /// a nonzero RSS in `/proc/<pid>/stat`, whose value Linux documents as inaccurate.
    fn ready_child() -> std::process::Child {
        use std::io::BufRead as _;
        use std::process::Stdio;
        let mut child = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(SCRIPT)
            .args(ARGS)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        let mut line = String::new();
        std::io::BufReader::new(child.stdout.as_mut().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(line, "ready\n");
        child
    }

    /// Leave `pid` a zombie: exited, not reaped.
    fn exit_unreaped(pid: u32) {
        // SAFETY: kill only sends a signal; a zeroed siginfo_t is valid and waitid only
        // writes it, and WNOWAIT leaves the child to be reaped later.
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGKILL);
            let mut info: libc::siginfo_t = std::mem::zeroed();
            libc::waitid(libc::P_PID, pid, &mut info, libc::WEXITED | libc::WNOWAIT);
        }
    }

    #[test]
    fn a_child_is_seen_with_its_group_then_as_a_zombie_then_not_at_all() {
        let mut child = ready_child();
        let pid = child.id();
        let p = get(pid).expect("the child is visible");
        assert_eq!((p.ppid, p.pgid, p.zombie), (std::process::id(), pid, false));
        assert!(list().unwrap().iter().any(|q| q.pid == pid));
        exit_unreaped(pid);
        let z = get(pid).expect("a zombie is listed");
        assert!(z.zombie && z.rss == 0, "{z:?}");
        child.wait().unwrap();
        assert_eq!(get(pid), None);
    }

    #[test]
    fn a_handle_reads_and_signals_its_own_process_only() {
        let mut child = ready_child();
        let pid = child.id();
        let h = Process::open(pid).unwrap();
        let id = h.identity().unwrap();
        // The shell binary, resolved (macOS's /bin/sh execs bash or dash; Linux's is a
        // link to dash or bash).
        let name = id
            .exe
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        assert!(
            id.exe.is_absolute() && id.exe.is_file() && ["sh", "bash", "dash"].contains(&name),
            "{id:?}"
        );
        // Spaces, parentheses and an empty argument survive.
        let mut want = vec!["-c", SCRIPT];
        want.extend(ARGS);
        assert_eq!(id.args[1..], want);
        h.signal(libc::SIGSTOP).unwrap();
        h.signal(libc::SIGCONT).unwrap();
        assert!(get(pid).is_some_and(|p| !p.zombie), "still running");
        // Gone: the handle reaches nothing, though `kill(pid)` would reach whatever
        // process gets the pid next.
        exit_unreaped(pid);
        child.wait().unwrap();
        let esrch = |e: io::Error| e.raw_os_error() == Some(libc::ESRCH);
        assert!(h.signal(libc::SIGHUP).is_err_and(esrch));
        assert!(h.identity().is_err());
        assert!(Process::open(pid).is_err());
    }

    /// The session and the environment as the child was started with them: what a
    /// recorded command's owner checks before it signals (docs/build.md BUILD-19).
    #[test]
    fn a_handle_reads_the_session_and_environment_of_its_process() {
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "echo ready; read x"])
            .env("HGL_AI_PROBE_NONCE", "n1")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        let mut line = String::new();
        std::io::BufRead::read_line(
            &mut std::io::BufReader::new(child.stdout.as_mut().unwrap()),
            &mut line,
        )
        .unwrap();
        let h = Process::open(child.id()).unwrap();
        // SAFETY: getsid(0) has no preconditions.
        assert_eq!(
            i64::from(h.session().unwrap()),
            i64::from(unsafe { libc::getsid(0) })
        );
        // macOS withholds another process's environment: there it is never carried.
        assert_eq!(
            h.carries("HGL_AI_PROBE_NONCE", "n1").unwrap(),
            cfg!(target_os = "linux")
        );
        assert!(!h.carries("HGL_AI_PROBE_NONCE", "n2").unwrap());
        // A whole entry only: not a prefix of the name, nor its value split elsewhere.
        assert!(!h.carries("HGL_AI_PROBE_NONC", "E=n1").unwrap());
        // Its start token is fixed for its life (with its pid, it names this process: two
        // processes started in one clock tick share a Linux start time).
        let token = h.start_token().unwrap();
        assert_eq!(h.start_token().unwrap(), token);
        exit_unreaped(child.id());
        child.wait().unwrap();
        assert!(h.carries("HGL_AI_PROBE_NONCE", "n1").is_err());
        assert!(h.session().is_err());
        assert!(h.start_token().is_err());
    }

    /// hgl-ai#778 r3 7180 F1: a recorded command's session is drained before its leader
    /// is reaped, however fast the leader exits: a command that exits at once, leaving a
    /// worker with a cleared environment in its session, never leaves the worker alive
    /// once `wait` returns.
    #[test]
    fn a_container_session_is_drained_before_its_leader_is_reaped() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..40 {
            let pidfile = dir.path().join(format!("worker.{i}"));
            let mut cmd = std::process::Command::new("/bin/sh");
            cmd.arg("-c").arg(format!(
                "exec 3<&0; /usr/bin/env -i /bin/cat <&3 >/dev/null 2>&1 & echo $! > '{}'; exit 0",
                pidfile.display()
            ));
            let spec =
                crate::CapSpec::new(1 << 30).with_kill_after(std::time::Duration::from_secs(1));
            let mut child = crate::CapCommand::new(spec, &cmd)
                .method(crate::Method::Rlimit)
                .container_session()
                .stdin(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let _input = child.take_stdin().unwrap();
            child.wait().unwrap();
            let pid: u32 = std::fs::read_to_string(&pidfile)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            assert!(
                get(pid).is_none_or(|p| p.zombie),
                "iteration {i}: the worker {pid} lives"
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn profile_probe_can_signal_both_waiting_shells_without_ending_them() {
        use std::io::Write as _;
        let mut shells = [ready_child(), ready_child()];
        let [leader, worker] = shells.each_ref().map(|p| p.id());
        let sample = macos::Sample {
            members: vec![
                Process::open(leader).unwrap(),
                Process::open(worker).unwrap(),
            ],
            rss: get(leader).unwrap().rss + get(worker).unwrap().rss,
            gap: None,
        };
        assert!(sample.verify_pair(leader, leader).is_err());
        sample.verify_pair(leader, worker).unwrap();
        for shell in &mut shells {
            shell.stdin.as_mut().unwrap().write_all(b"done\n").unwrap();
            assert!(shell.wait().unwrap().success());
        }
        assert!(sample.verify_pair(leader, worker).is_err());
    }

    /// The pid moved to another process between the lookup and the signal: that process
    /// gets nothing (macOS: a token of the pid's previous holder).
    #[cfg(target_os = "macos")]
    #[test]
    fn a_reused_pid_is_not_signalled() {
        let mut child = ready_child();
        let pid = child.id();
        let now = Process::open(pid).unwrap();
        let before = Process {
            pid,
            handle: now.handle.older(),
        };
        let esrch = |e: io::Error| e.raw_os_error() == Some(libc::ESRCH);
        assert!(before.signal(libc::SIGKILL).is_err_and(esrch));
        assert!(before.identity().is_err_and(esrch));
        assert!(get(pid).is_some_and(|p| !p.zombie), "the new holder lives");
        now.signal(libc::SIGKILL).unwrap();
        child.wait().unwrap();
    }
}
