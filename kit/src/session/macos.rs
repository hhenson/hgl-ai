use super::{Entry, darwin};
use std::{ffi::c_int, io};

// new-copy: exception: cap #7669 will use the kit's libproc listing.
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

// new-copy: exception: cap #7669 will use bsd and task_info for these libproc reads.
fn pidinfo<T>(pid: c_int, flavor: c_int, arg: u64) -> Option<T> {
    let size = c_int::try_from(size_of::<T>()).ok()?;
    let mut v = std::mem::MaybeUninit::<T>::zeroed();
    // SAFETY: v has room for `size` bytes, and T is one of libc's plain C structs for
    // `flavor`, valid for any bytes.
    let n = unsafe { libc::proc_pidinfo(pid, flavor, arg, v.as_mut_ptr().cast(), size) };
    // SAFETY: the call filled the whole struct (or it was zeroed, a valid value).
    (n == size).then(|| unsafe { v.assume_init() })
}

// new-copy: exception: cap #7669, builder #7670 and tester #7671 move to this Darwin ABI separately.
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
    birth: (u64, u64),
}

impl Handle {
    pub fn open(pid: u32) -> io::Result<Handle> {
        let (idversion, uniqueid) = generation(pid)?;
        let b = bsd(pid)?;
        if generation(pid)? != (idversion, uniqueid) {
            return Err(io::Error::other("process changed"));
        }
        Ok(Handle {
            pid,
            idversion,
            uniqueid,
            birth: (b.pbi_start_tvsec, b.pbi_start_tvusec),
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

    pub fn exited(&self) -> io::Result<bool> {
        Ok(bsd(self.pid)?.pbi_status == libc::SZOMB)
    }

    pub fn current(&self) -> io::Result<bool> {
        Ok(generation(self.pid)?.1 == self.uniqueid)
    }

    pub(super) fn start_token(&self) -> io::Result<u64> {
        self.still(self.pid)?;
        Ok(self.uniqueid)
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

/// Darwin process state, including unreaped zombies, sampled by PID.
pub fn bsd(pid: u32) -> io::Result<libc::proc_bsdinfo> {
    pidinfo::<libc::proc_bsdinfo>(pid as c_int, libc::PROC_PIDTBSDINFO, 1)
        .filter(|b| b.pbi_pid == pid)
        .ok_or_else(|| io::Error::other("cannot verify process state"))
}

pub(super) fn child_birth(pid: u32) -> io::Result<u128> {
    let b = bsd(pid)?;
    if b.pbi_ppid != std::process::id() || b.pbi_status != libc::SZOMB {
        return Err(io::Error::other("expected an unreaped child"));
    }
    darwin::birth(b.pbi_start_tvsec, b.pbi_start_tvusec)
        .ok_or_else(|| io::Error::other("missing child birth time"))
}

/// Darwin process and memory statistics from one read of a live process.
pub fn task_info(pid: u32) -> Option<libc::proc_taskallinfo> {
    pidinfo::<libc::proc_taskallinfo>(c_int::try_from(pid).ok()?, libc::PROC_PIDTASKALLINFO, 0)
        .filter(|info| info.pbsd.pbi_pid == pid)
}

impl Handle {
    // A zombie can lose its task and stop answering the generation query.
    pub fn held(&self, pid: u32) -> io::Result<()> {
        let b = bsd(pid)?;
        if b.pbi_status == libc::SZOMB && self.birth == (b.pbi_start_tvsec, b.pbi_start_tvusec) {
            return Ok(());
        }
        if generation(pid)?.1 == self.uniqueid {
            return Ok(());
        }
        Err(io::Error::other("lost session leader"))
    }
}

pub(super) const PASSES: usize = 2;

// Observe identity before checking the SID. Matching it after the next
// proc_listallpids brackets that enumeration. A zombie may no longer have
// a task, so use its BSD birth record in a separate namespace.
pub(super) fn lists() -> impl FnMut() -> io::Result<Vec<Entry>> {
    let mut previous = None;
    move || {
        // Only the verification pass needs evidence from before the list.
        let before = previous.and_then(birth_table);
        let mut entries = list()?;
        previous = Some(entries.len());
        if let Some(births) = before {
            darwin::mark_before(&mut entries, &births);
        }
        Ok(entries)
    }
}

fn list() -> io::Result<Vec<Entry>> {
    let mut entries: Vec<_> = pids()?
        .into_iter()
        .map(|pid| {
            let mut zombie = false;
            let identity = generation(pid)
                .ok()
                .filter(|(_, id)| *id != 0)
                .map(|(_, id)| u128::from(id))
                .or_else(|| {
                    let b = bsd(pid).ok()?;
                    zombie = b.pbi_status == libc::SZOMB;
                    darwin::birth(b.pbi_start_tvsec, b.pbi_start_tvusec)
                });
            Entry {
                pid,
                identity,
                zombie,
                before: None,
            }
        })
        .collect();
    if entries.iter().any(|e| e.identity.is_none())
        && let Some(births) = birth_table(entries.len())
    {
        darwin::supplement(&mut entries, &births);
    }
    Ok(entries)
}

// Seatbelt permits listpids and sysctl-read but can restrict pidinfo to
// the same sandbox. Keep the original PID list even on failure: still
// signal verified members and leave any missing evidence inconclusive.
fn birth_table(count: usize) -> Option<darwin::Births> {
    let me = std::process::id();
    let info = bsd(me).ok()?;
    let own = darwin::birth(info.pbi_start_tvsec, info.pbi_start_tvusec)?;
    let mut table = vec![0u8; (count + 64) * darwin::RECORD];
    let bytes = query(libc::KERN_PROC_ALL, 0, &mut table)?;
    darwin::table_births(bytes, (me, own))
}

fn query(kind: c_int, pid: c_int, table: &mut [u8]) -> Option<&[u8]> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROC, kind, pid];
    let mut size = table.len();
    // SAFETY: mib names a read-only query. The output buffer holds size bytes.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as _,
            table.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc == 0 { table.get(..size) } else { None }
}

pub fn zombie(pid: u32) -> bool {
    bsd(pid).is_ok_and(|b| b.pbi_status == libc::SZOMB)
}

pub(super) fn unchanged(entry: Entry) -> bool {
    let mut row = [0; darwin::RECORD];
    query(libc::KERN_PROC_PID, entry.pid as c_int, &mut row)
        .is_some_and(|after| darwin::unchanged(entry, after))
}

#[cfg(all(test, feature = "integration"))]
mod integration {
    use super::Handle;
    use crate::session::Process;
    use std::process::{Command, Stdio};

    #[test]
    fn stale_audit_token_cannot_signal_the_current_pid_holder() {
        let mut child = Command::new("cat").stdin(Stdio::piped()).spawn().unwrap();
        let pid = child.id();
        let current = Process::open(pid);
        let results = current.map(|current| {
            let stale = Process {
                pid,
                handle: Handle {
                    idversion: current.handle.idversion.wrapping_sub(1),
                    ..current.handle
                },
            };
            let signal = stale.signal(libc::SIGKILL);
            let stale_token = stale.start_token();
            let current_token = current.start_token();
            (signal, stale_token, current_token, current.handle.uniqueid)
        });
        // Waiting closes the pipe, letting the current holder exit on EOF.
        assert!(
            child.wait().unwrap().success(),
            "the current holder was killed"
        );
        let (signal, stale_token, current_token, uniqueid) = results.unwrap();
        assert_eq!(signal.unwrap_err().raw_os_error(), Some(libc::ESRCH));
        assert_eq!(stale_token.unwrap_err().raw_os_error(), Some(libc::ESRCH));
        assert_eq!(current_token.unwrap(), uniqueid);
    }
}
