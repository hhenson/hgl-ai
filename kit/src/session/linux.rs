use super::Entry;
use std::io;
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::fs::{DirEntryExt, MetadataExt};

// new-copy: exception: cap #7669 will use the kit's process listing.
pub fn pids() -> io::Result<Vec<u32>> {
    Ok(list()?.into_iter().map(|entry| entry.pid).collect())
}

// procfs creates a new directory inode for a replacement process. Keep
// the inode from getdents itself, never a lookup of the PID after listing.
// A failed cache fill can supply a placeholder inode (1).
pub(super) fn list() -> io::Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for entry in std::fs::read_dir("/proc")? {
        let entry = entry?;
        if let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse().ok()) {
            let ino = entry.ino();
            entries.push(Entry {
                pid,
                identity: (ino > 1).then_some(u128::from(ino)),
                zombie: false,
            });
        }
    }
    Ok(entries)
}

pub(super) fn unchanged(entry: Entry) -> bool {
    entry.identity.is_some_and(|ino| {
        std::fs::metadata(format!("/proc/{}", entry.pid)).is_ok_and(|m| u128::from(m.ino()) == ino)
    })
}

// new-copy: exception: cap #7669 will use Process::open for pidfds.
/// A pidfd.
pub struct Handle(OwnedFd);

impl Handle {
    // new-copy: exception: cap #7669 will use this pidfd constructor via Process::open.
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
    pub fn held(&self, pid: u32) -> io::Result<()> {
        self.still(pid)
    }

    // new-copy: exception: cap #7669 and tester #7671 move to this pidfd check separately.
    pub fn still(&self, _pid: u32) -> io::Result<()> {
        self.signal(0)
    }

    // A live pidfd rules out reassignment of its PID.
    pub fn current(&self) -> io::Result<bool> {
        Ok(!self.exited()?)
    }

    // new-copy: exception: builder #7670 moves to this pidfd signal separately.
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
    // A pidfd becomes readable when the entire thread group has exited.
    pub fn exited(&self) -> io::Result<bool> {
        let mut fd = libc::pollfd {
            fd: self.0.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: fd is one writable pollfd, borrowed for the call.
        match unsafe { libc::poll(&mut fd, 1, 0) } {
            -1 => Err(io::Error::last_os_error()),
            0 => Ok(false),
            _ if fd.revents & libc::POLLIN != 0 => Ok(true),
            _ => Err(io::Error::other("cannot read pidfd state")),
        }
    }
}
