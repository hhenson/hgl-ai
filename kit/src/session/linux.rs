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
                #[cfg(test)]
                before: None,
            });
        }
    }
    Ok(entries)
}

// /proc is walked in PID order, not atomically. A parent missed in the
// first walk can leave a new child anywhere. During the second walk that
// child can pass work behind the directory cursor only if PID allocation
// has wrapped since the first walk began. Check even when the parent was
// gone before the first directory entry could be read.
pub(super) fn lists() -> impl FnMut() -> io::Result<Vec<Entry>> {
    ordered_lists(list, allocation)
}

struct Allocation {
    last: u64,
    limit: u64,
    threads: u64,
    forks: u64,
}

fn allocation() -> io::Result<Allocation> {
    let invalid = || io::Error::other("cannot verify PID allocation during session cleanup");
    let stat = std::fs::read_to_string("/proc/stat")?;
    let forks = stat
        .lines()
        .find_map(|line| line.strip_prefix("processes "))
        .and_then(|n| n.parse().ok())
        .ok_or_else(invalid)?;
    let load = std::fs::read_to_string("/proc/loadavg")?;
    let threads = load
        .split_whitespace()
        .nth(3)
        .and_then(|n| n.split_once('/'))
        .and_then(|(_, n)| n.parse().ok())
        .ok_or_else(invalid)?;
    let number = |path| -> io::Result<u64> {
        std::fs::read_to_string(path)?
            .trim()
            .parse()
            .map_err(|_| invalid())
    };
    let limit = number("/proc/sys/kernel/pid_max")?;
    let last = number("/proc/sys/kernel/ns_last_pid")?;
    Ok(Allocation {
        last,
        limit,
        threads,
        forks,
    })
}

fn ordered_lists(
    mut read: impl FnMut() -> io::Result<Vec<Entry>>,
    mut sample: impl FnMut() -> io::Result<Allocation>,
) -> impl FnMut() -> io::Result<Vec<Entry>> {
    let mut first = None;
    move || {
        let before = sample();
        let entries = read()?;
        // A missing allocation sample blocks proof of emptiness, never
        // the first sweep's opportunity to signal known members.
        let Some(start) = first.take() else {
            first = Some(before);
            return Ok(entries);
        };
        let start = start?;
        let middle = before?;
        let end = sample()?;
        // Also reject a possible whole lap between samples. Each existing
        // thread can keep a TID, group and session number allocated. Allow
        // the same for every new fork and exclude Linux's reserved low PIDs.
        let occupied = start
            .threads
            .saturating_add(end.forks.saturating_sub(start.forks))
            .saturating_mul(3)
            .saturating_add(300);
        if start.limit != middle.limit
            || middle.limit != end.limit
            || start.last > middle.last
            || middle.last > end.last
            || end.forks < start.forks
            || (occupied >= start.limit && middle.forks != end.forks)
        {
            return Err(io::Error::other(
                "possible PID wrap during session enumeration",
            ));
        }
        Ok(entries)
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{Seen, census};
    use std::collections::HashSet;

    #[test]
    fn a_fork_behind_the_directory_cursor_invalidates_the_empty_walk() {
        for (last, forks, clean) in [(301, 2, false), (4000, 5000, false), (3999, 1, true)] {
            let mut samples = [(3998, 0), (3999, 1), (last, forks)].into_iter();
            let mut walks = [vec![7, 9], vec![7]].into_iter();
            let lists = ordered_lists(
                || {
                    Ok(walks
                        .next()
                        .unwrap()
                        .into_iter()
                        .map(|pid| Entry {
                            pid,
                            identity: Some(pid.into()),
                            zombie: false,
                            before: None,
                        })
                        .collect())
                },
                || {
                    let (last, forks) = samples.next().unwrap();
                    Ok(Allocation {
                        last,
                        limit: 4096,
                        threads: 10,
                        forks,
                    })
                },
            );
            let result = census(
                7,
                &mut HashSet::new(),
                lists,
                |entry, _| {
                    if entry.pid == 9 {
                        // 9 forks 3999 before inspection. While the next walk
                        // is past 301 but before 3999, 3999 forks 301 and
                        // is reaped. Neither child appears in that walk.
                        Ok(Seen::<()>::Missing)
                    } else {
                        Ok(Seen::NewlyDead)
                    }
                },
                || Ok(()),
                |_| panic!("no visible member"),
            );
            assert_eq!(matches!(result, Ok(true)), clean);
        }
    }
}
