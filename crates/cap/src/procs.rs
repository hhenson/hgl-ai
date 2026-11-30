//! The process table without `ps`: `/proc` on Linux, libproc on macOS.
//!
//! On macOS `/bin/ps` is setuid root, and the kernel refuses to exec a setuid binary from
//! any sandboxed process, so `ps` fails inside a Seatbelt profile (hgl-ai#407). libproc
//! works there and lists only what the profile lets the caller see (`process-info*` on
//! `same-sandbox` targets). Other systems get an empty table.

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

/// Every process visible to this one.
pub fn list() -> Vec<Proc> {
    imp::pids().into_iter().filter_map(imp::get).collect()
}

/// One process, if it exists and is visible here (a zombie included).
pub fn get(pid: u32) -> Option<Proc> {
    imp::get(pid)
}

/// The executable of `pid`: its full path on macOS, its command name (`comm`) on Linux.
/// `None` when the process is gone or not visible here.
pub fn exe(pid: u32) -> Option<PathBuf> {
    imp::exe(pid)
}

#[cfg(target_os = "linux")]
mod imp {
    use super::Proc;
    use std::path::PathBuf;

    pub fn pids() -> Vec<u32> {
        let Ok(dir) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        dir.flatten()
            .filter_map(|e| e.file_name().to_str()?.parse().ok())
            .collect()
    }

    pub fn get(pid: u32) -> Option<Proc> {
        // SAFETY: sysconf has no preconditions.
        let page = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).unwrap_or(4096);
        let stat = crate::read_limited(format!("/proc/{pid}/stat"), crate::SMALL_READ).ok()?;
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

    pub fn exe(pid: u32) -> Option<PathBuf> {
        let comm = crate::read_limited(format!("/proc/{pid}/comm"), crate::SMALL_READ).ok()?;
        let comm = comm.trim_end_matches('\n');
        (!comm.is_empty()).then(|| PathBuf::from(comm))
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::Proc;
    use std::ffi::{OsStr, c_int, c_void};
    use std::os::unix::ffi::OsStrExt as _;
    use std::path::PathBuf;

    /// Bound on the pid list: far above `kern.maxproc`.
    const MAX_PIDS: usize = 1 << 20;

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

    pub fn get(pid: u32) -> Option<Proc> {
        let p = c_int::try_from(pid).ok()?;
        // A nonzero argument makes `PROC_PIDTBSDINFO` answer for a zombie too (with 0 it
        // fails with ESRCH); `PROC_PIDTASKINFO` never does.
        let bsd: libc::proc_bsdinfo = pidinfo(p, libc::PROC_PIDTBSDINFO, 1)?;
        if bsd.pbi_pid != pid {
            return None;
        }
        let zombie = bsd.pbi_status == libc::SZOMB;
        let rss = if zombie {
            0
        } else {
            pidinfo::<libc::proc_taskinfo>(p, libc::PROC_PIDTASKINFO, 0)
                .map_or(0, |t| t.pti_resident_size)
        };
        Some(Proc {
            pid,
            ppid: bsd.pbi_ppid,
            pgid: bsd.pbi_pgid,
            zombie,
            rss,
        })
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

    pub fn exe(pid: u32) -> Option<PathBuf> {
        let p = c_int::try_from(pid).ok()?;
        let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        let len = u32::try_from(buf.len()).ok()?;
        // SAFETY: buf holds `len` bytes; the call writes at most that many.
        let n = unsafe { libc::proc_pidpath(p, buf.as_mut_ptr().cast(), len) };
        let n = usize::try_from(n).ok().filter(|n| *n > 0)?;
        buf.truncate(n.min(buf.len()));
        Some(PathBuf::from(OsStr::from_bytes(&buf)))
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod imp {
    use super::Proc;
    use std::path::PathBuf;

    pub fn pids() -> Vec<u32> {
        Vec::new()
    }
    pub fn get(_pid: u32) -> Option<Proc> {
        None
    }
    pub fn exe(_pid: u32) -> Option<PathBuf> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_process_and_its_parent_are_listed() {
        let me = std::process::id();
        let ppid = std::os::unix::process::parent_id();
        let all = list();
        let mine = all.iter().find(|p| p.pid == me).expect("listed");
        assert_eq!(mine.ppid, ppid);
        // SAFETY: getpgrp has no preconditions.
        assert_eq!(i64::from(mine.pgid), i64::from(unsafe { libc::getpgrp() }));
        assert!(!mine.zombie);
        assert!(mine.rss > 0);
        assert_eq!(get(me).map(|p| p.ppid), Some(ppid));
    }

    #[test]
    fn a_child_is_seen_with_its_group_then_as_a_zombie_then_not_at_all() {
        use std::os::unix::process::CommandExt as _;
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id();
        let p = get(pid).expect("the child is visible");
        assert_eq!((p.ppid, p.pgid, p.zombie), (std::process::id(), pid, false));
        assert!(list().iter().any(|q| q.pid == pid));
        let path = exe(pid).expect("the child's executable");
        assert_eq!(path.file_name().and_then(|n| n.to_str()), Some("sleep"));
        // SAFETY: kill only sends a signal.
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        // Not reaped yet: a zombie. Waiting on it with WNOWAIT leaves it one.
        // SAFETY: a zeroed siginfo_t is valid; waitid only writes it.
        unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            libc::waitid(libc::P_PID, pid, &mut info, libc::WEXITED | libc::WNOWAIT);
        }
        assert!(get(pid).is_some_and(|p| p.zombie), "{:?}", get(pid));
        child.wait().unwrap();
        assert_eq!(get(pid), None);
        assert_eq!(exe(pid), None);
    }

    #[test]
    fn no_such_pid() {
        // Above any pid the kernels hand out.
        assert_eq!(get(i32::MAX as u32), None);
        assert_eq!(exe(i32::MAX as u32), None);
        assert_eq!(get(u32::MAX), None);
    }
}
