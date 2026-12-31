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
    #[cfg(target_os = "macos")]
    if !readable() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "cannot list processes: the sandbox refuses process information",
        ));
    }
    Ok(hgl_ai_kit::session::pids()?
        .into_iter()
        .filter_map(imp::get)
        .collect())
}

/// Whether this process can read any process, itself included. Under the single-user
/// Seatbelt rules it gets the pids and nothing about them (hgl-ai#5423): that is a list
/// that failed, not an empty one.
#[cfg(target_os = "macos")]
pub(crate) fn readable() -> bool {
    imp::get(std::process::id()).is_some()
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
pub struct Process(hgl_ai_kit::session::Process);

impl Process {
    pub fn open(pid: u32) -> io::Result<Self> {
        hgl_ai_kit::session::Process::open(pid).map(Self)
    }

    pub fn pid(&self) -> u32 {
        self.0.pid()
    }

    /// The executable and arguments of this process. `ESRCH` when it exited or its pid
    /// moved to another process while they were read.
    pub fn identity(&self) -> io::Result<Identity> {
        let id = imp::identity(self.pid())?;
        self.verify()?;
        Ok(id)
    }

    /// Send `sig` to this process. `ESRCH` when it is gone, even if its pid was reused.
    pub fn signal(&self, sig: libc::c_int) -> io::Result<()> {
        self.0.signal(sig)
    }

    /// The session this process is in. `ESRCH` when it exited or its pid moved to another
    /// process while it was read.
    pub fn session(&self) -> io::Result<u32> {
        self.0.session()
    }

    /// A number fixed for this process's life that a later process with its pid does not
    /// share: its start time in clock ticks since boot (Linux), its unique id (macOS).
    /// `ESRCH` when it exited or its pid moved to another process while it was read.
    pub fn start_token(&self) -> io::Result<u64> {
        let token = imp::start_token(self.pid())?;
        self.verify()?;
        Ok(token)
    }

    fn verify(&self) -> io::Result<()> {
        self.0.session().map(|_| ())
    }

    /// Whether this process's environment, as it was at its exec, has `key=value`.
    /// macOS withholds another process's environment from a caller that is not root:
    /// there this is `false` for every process but this one. `ESRCH`
    /// when it exited or its pid moved to another process while it was read.
    pub fn carries(&self, key: &str, value: &str) -> io::Result<bool> {
        let want = format!("{key}={value}");
        let found = imp::environ(self.pid())?
            .iter()
            .any(|e| e.as_encoded_bytes() == want.as_bytes());
        self.verify()?;
        Ok(found)
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use super::{Identity, Proc};
    use std::ffi::OsString;
    use std::io;
    use std::os::unix::ffi::OsStringExt as _;

    /// Bound on `/proc/<pid>/cmdline`.
    const ARGS_READ: u64 = 1 << 20;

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

    use hgl_ai_kit::session::{bsd, task_info};

    pub fn get(pid: u32) -> Option<Proc> {
        if let Some(all) = task_info(pid) {
            return Some(proc(&all.pbsd, all.ptinfo.pti_resident_size));
        }
        bsd(pid).ok().map(|info| proc(&info, 0))
    }

    pub(super) fn zombie_birth(pid: u32) -> Option<(u64, u64)> {
        let b = bsd(pid).ok()?;
        (b.pbi_status == libc::SZOMB).then_some((b.pbi_start_tvsec, b.pbi_start_tvusec))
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

    // Keep the unique ID format of existing takeover records.
    pub fn start_token(pid: u32) -> io::Result<u64> {
        #[repr(C)]
        struct UniqueIdentifier {
            uuid: [u8; 16],
            unique_id: u64,
            parent_unique_id: u64,
            version: i32,
            original_parent_version: i32,
            reserved: [u64; 2],
        }

        const PROC_PIDUNIQIDENTIFIERINFO: c_int = 17;
        let mut info = std::mem::MaybeUninit::<UniqueIdentifier>::uninit();
        let size = size_of::<UniqueIdentifier>() as c_int;
        // SAFETY: the flavor writes this layout and the buffer holds size bytes.
        let read = unsafe {
            libc::proc_pidinfo(
                pid as c_int,
                PROC_PIDUNIQIDENTIFIERINFO,
                0,
                info.as_mut_ptr().cast(),
                size,
            )
        };
        if read == size {
            // SAFETY: libproc filled the structure.
            Ok(unsafe { info.assume_init() }.unique_id)
        } else {
            Err(io::Error::from_raw_os_error(libc::ESRCH))
        }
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

crate::integration_items!("src_procs.rs");
