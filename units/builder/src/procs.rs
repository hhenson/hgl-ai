//! The process table without `ps`: `/proc` on Linux, libproc on macOS.
//!
//! On macOS `/bin/ps` is setuid root, and the kernel refuses to exec a setuid binary from
//! any sandboxed process, so `ps` fails inside a Seatbelt profile (hgl-ai#407). libproc
//! works there and lists what the profile lets the caller see. Other systems get an
//! empty table.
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
    #[cfg(target_os = "linux")]
    pub sid: u32,
    /// Exited and not yet reaped.
    pub zombie: bool,
    /// Resident bytes; 0 where they cannot be read (a zombie, another user's process).
    pub rss: u64,
}

/// Every process visible to this one.
pub fn list() -> Vec<Proc> {
    imp::pids().into_iter().filter_map(imp::get).collect()
}

/// As [`list`], but an error where a process could be missing. Linux only.
pub fn table() -> io::Result<Vec<Proc>> {
    imp::table()
}

/// Whether a read failed because its process has exited.
pub fn is_gone(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ESRCH)
}

/// Whether the kernel says that no process has `pid`, not even a zombie. The other reads
/// here can fail for one that lives, and on macOS they give `ESRCH` for any failure.
pub fn is_absent(pid: u32) -> bool {
    let Some(pid) = libc::pid_t::try_from(pid).ok().filter(|pid| *pid > 1) else {
        return false;
    };
    // SAFETY: signal 0 is not sent, and kill has no memory-safety preconditions.
    let sent = unsafe { libc::kill(pid, 0) };
    sent != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

/// The cgroup of a process, from the root of the unified hierarchy, with a `/` at its end.
/// Linux only.
pub fn cgroup(pid: u32) -> io::Result<String> {
    imp::cgroup(pid)
}

/// One process, if it exists and is visible here (a zombie included). Every field comes
/// from one read of one process.
pub fn get(pid: u32) -> Option<Proc> {
    imp::get(pid)
}

/// This start of the host: another value after each boot. `None` where it cannot be read.
pub fn boot_id() -> Option<String> {
    imp::boot_id().filter(|id| !id.is_empty())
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
        Ok(self.carried(key, &[value])?.is_some())
    }

    /// Which of `values` the environment has for `key`, as [`Self::carries`] reads it.
    pub fn carried(&self, key: &str, values: &[&str]) -> io::Result<Option<usize>> {
        let environ = imp::environ(self.pid)?;
        self.handle.still(self.pid)?;
        Ok(environ.iter().find_map(|e| {
            let value = e.as_encoded_bytes().strip_prefix(key.as_bytes())?;
            let value = value.strip_prefix(b"=")?;
            values.iter().position(|v| v.as_bytes() == value)
        }))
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

    pub fn pids() -> Vec<u32> {
        let Ok(dir) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        dir.flatten()
            .filter_map(|e| e.file_name().to_str()?.parse().ok())
            .collect()
    }

    pub fn boot_id() -> Option<String> {
        let id = crate::read_limited("/proc/sys/kernel/random/boot_id", crate::SMALL_READ);
        Some(id.ok()?.trim().to_owned())
    }

    pub fn get(pid: u32) -> Option<Proc> {
        read(pid).ok()
    }

    fn read(pid: u32) -> io::Result<Proc> {
        // SAFETY: sysconf has no preconditions.
        let page = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).unwrap_or(4096);
        let stat = crate::read_limited(format!("/proc/{pid}/stat"), crate::SMALL_READ)?;
        parse_stat(pid, &stat, page).ok_or_else(|| io::ErrorKind::InvalidData.into())
    }

    pub fn cgroup(pid: u32) -> io::Result<String> {
        let text = crate::read_limited(format!("/proc/{pid}/cgroup"), crate::SMALL_READ)?;
        let path = text.lines().find_map(|line| line.strip_prefix("0::"));
        let path = path.ok_or(io::ErrorKind::InvalidData)?;
        Ok(format!("{}/", path.trim_end_matches('/')))
    }

    pub fn table() -> io::Result<Vec<Proc>> {
        let mut table = Vec::new();
        for entry in std::fs::read_dir("/proc")? {
            let name = entry?.file_name();
            let Some(pid) = name.to_str().and_then(|n| n.parse().ok()) else {
                continue;
            };
            match read(pid) {
                Ok(p) => table.push(p),
                Err(e) if super::is_gone(&e) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(table)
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
            sid: f.get(3)?.parse().ok()?,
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

        /// The process is still there (a zombie counts), so its pid was not reused. One
        /// that this user may not signal is there too.
        pub fn still(&self, _pid: u32) -> io::Result<()> {
            match self.signal(0) {
                Err(e) if e.raw_os_error() == Some(libc::EPERM) => Ok(()),
                sent => sent,
            }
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
    use std::ffi::{OsStr, OsString, c_int, c_void};
    use std::io;
    use std::os::unix::ffi::OsStrExt as _;
    use std::path::PathBuf;

    /// Bound on the pid list: far above `kern.maxproc`.
    const MAX_PIDS: usize = 1 << 20;
    /// Bound on a process's argument area (`kern.argmax` is 1 MiB).
    const MAX_ARGS: usize = 4 << 20;

    pub fn table() -> io::Result<Vec<Proc>> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub fn cgroup(_pid: u32) -> io::Result<String> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub fn pids() -> Vec<u32> {
        // SAFETY: a null buffer asks for the count only.
        let n = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
        let Ok(n) = usize::try_from(n) else {
            return Vec::new();
        };
        // Room for processes started between the two calls; a full buffer is retried.
        let mut cap = (n + 64).min(MAX_PIDS);
        loop {
            let mut buf = vec![0 as libc::pid_t; cap];
            let bytes = c_int::try_from(cap * size_of::<libc::pid_t>()).unwrap_or(c_int::MAX);
            // SAFETY: buf holds `bytes` bytes; the call writes at most that many.
            let got = unsafe { libc::proc_listallpids(buf.as_mut_ptr().cast::<c_void>(), bytes) };
            let Ok(got) = usize::try_from(got) else {
                return Vec::new();
            };
            if got < cap || cap == MAX_PIDS {
                buf.truncate(got.min(cap));
                return buf
                    .into_iter()
                    .filter_map(|p| u32::try_from(p).ok())
                    .filter(|p| *p > 0)
                    .collect();
            }
            cap = (cap * 2).min(MAX_PIDS);
        }
    }

    pub fn boot_id() -> Option<String> {
        let mut buf = [0u8; 64];
        let mut size = buf.len();
        // SAFETY: the name is NUL-terminated and buf holds `size` bytes; the call writes
        // at most that many and sets `size`.
        let r = unsafe {
            libc::sysctlbyname(
                c"kern.bootsessionuuid".as_ptr(),
                buf.as_mut_ptr().cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        let id = std::ffi::CStr::from_bytes_until_nul(buf.get(..size)?).ok()?;
        (r == 0).then(|| id.to_string_lossy().into_owned())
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
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod imp {
    use super::{Identity, Proc};
    use std::io;

    fn none() -> io::Error {
        io::Error::from(io::ErrorKind::Unsupported)
    }
    pub fn table() -> io::Result<Vec<Proc>> {
        Err(none())
    }
    pub fn cgroup(_pid: u32) -> io::Result<String> {
        Err(none())
    }
    pub fn pids() -> Vec<u32> {
        Vec::new()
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
