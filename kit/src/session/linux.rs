use super::{Entry, Listing};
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
fn list() -> io::Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for entry in std::fs::read_dir("/proc")? {
        let entry = entry?;
        if let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse().ok()) {
            let ino = entry.ino();
            entries.push(Entry {
                identity: (ino > 1).then_some(u128::from(ino)),
                ..Entry::unidentified(pid)
            });
        }
    }
    Ok(entries)
}

// On a busy host some unrelated process always exits between a list and its
// inspection, and its session can no longer be told. So the second pass also
// walks the PIDs assigned since before the first list, in order: an exit at
// one of those hides no child. It lists /proc twice as well, for what the
// walk cannot order:
// - Before the walk, for a PID that was reserved before the first sample but
//   became visible only after the first list. Its children have later PIDs.
// - Before and after it, for a PID that the cursor does not tell, such as
//   one chosen with clone3's set_tid, or one after a wrap by failed launches.
// A new process at a PID before the walk must stay to be inspected.
pub(super) fn lists() -> impl FnMut() -> io::Result<Listing<'static>> {
    ordered_lists(list, |path| std::fs::read_to_string(path))
}

const CURSOR: &str = "/proc/sys/kernel/ns_last_pid";

fn invalid() -> io::Error {
    io::Error::other("cannot verify PID allocation during session cleanup")
}

fn wrapped() -> io::Error {
    io::Error::other("possible PID wrap during session enumeration")
}

fn number(text: &str) -> io::Result<u64> {
    text.trim().parse().map_err(|_| invalid())
}

enum Edge {
    Before,
    After,
}

struct Allocation {
    last: u64,
    limit: u64,
    threads: u64,
    forks: u64,
}

fn allocation(edge: Edge, read: impl Fn(&str) -> io::Result<String>) -> io::Result<Allocation> {
    // Enclose both cursor readings in the fork-count interval. Otherwise
    // launches during a pause before the closing cursor can hide a wrap
    // without contributing to the bound on a whole lap.
    let load = "/proc/loadavg";
    let limit = "/proc/sys/kernel/pid_max";
    let (stat, load, limit, last) = match edge {
        Edge::Before => (
            read("/proc/stat")?,
            read(load)?,
            read(limit)?,
            read(CURSOR)?,
        ),
        Edge::After => {
            let last = read(CURSOR)?;
            let limit = read(limit)?;
            let load = read(load)?;
            (read("/proc/stat")?, load, limit, last)
        }
    };
    let last = number(&last)?;
    let forks = stat
        .lines()
        .find_map(|line| line.strip_prefix("processes "))
        .and_then(|n| n.parse().ok())
        .ok_or_else(invalid)?;
    let threads = load
        .split_whitespace()
        .nth(3)
        .and_then(|n| n.split_once('/'))
        .and_then(|(_, n)| n.parse().ok())
        .ok_or_else(invalid)?;
    let limit = number(&limit)?;
    Ok(Allocation {
        last,
        limit,
        threads,
        forks,
    })
}

fn ordered_lists<'a>(
    list: impl Fn() -> io::Result<Vec<Entry>> + Copy + 'a,
    read: impl Fn(&str) -> io::Result<String> + Copy + 'a,
) -> impl FnMut() -> io::Result<Listing<'a>> {
    let mut first = None;
    move || {
        // A missing allocation sample blocks proof of emptiness, never
        // the first sweep's opportunity to signal known members.
        let Some(start) = first.take() else {
            first = Some(allocation(Edge::Before, read));
            return Ok(list()?.into());
        };
        let start = start?;
        let last = u32::try_from(start.last).map_err(|_| invalid())?;
        let again = std::iter::once_with(list).flat_map(|listed| match listed {
            Ok(entries) => entries.into_iter().map(Ok).collect(),
            Err(e) => vec![Err(e)],
        });
        Ok(Listing {
            snapshot: list()?,
            rest: Box::new(walk(start, read).chain(again)),
            walked_after: Some(last),
        })
    }
}

// Yield each PID assigned since `start`, until the cursor has not moved past
// the last one inspected. Thread IDs and PIDs already free are among them.
fn walk(
    start: Allocation,
    read: impl Fn(&str) -> io::Result<String>,
) -> impl Iterator<Item = io::Result<Entry>> {
    let mut at = start.last;
    let mut last = start.last;
    let mut next = move || {
        if at == last {
            last = number(&read(CURSOR)?)?;
            if last < at {
                return Err(wrapped());
            }
            if last == at {
                // Sample the rest only now: it takes long enough for new launches.
                no_wrap(&start, at, &allocation(Edge::After, &read)?)?;
                return Ok(None);
            }
        }
        at += 1;
        let pid = u32::try_from(at).map_err(|_| invalid())?;
        Ok(Some(Entry::unidentified(pid)))
    };
    let mut ended = false;
    std::iter::from_fn(move || {
        if ended {
            return None;
        }
        let entry = next().transpose();
        ended = !matches!(entry, Some(Ok(_)));
        entry
    })
}

// PIDs are in the order of assignment only if allocation has not wrapped
// between the first sample and the walk's last reading of the cursor.
fn no_wrap(start: &Allocation, at: u64, end: &Allocation) -> io::Result<()> {
    // Also reject a possible whole lap between samples. Each existing
    // thread can keep a TID, group and session number allocated. Allow
    // the same for every new fork and exclude Linux's reserved low PIDs.
    // The count leaves out failed launches: see the lists around the walk.
    let occupied = start
        .threads
        .saturating_add(end.forks.saturating_sub(start.forks))
        .saturating_mul(3)
        .saturating_add(300);
    if start.limit != end.limit
        || end.last < at
        || end.forks < start.forks
        || (occupied >= start.limit && start.forks != end.forks)
    {
        return Err(wrapped());
    }
    Ok(())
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
    use std::cell::{Cell, RefCell};
    use std::collections::HashSet;

    // The allocation counters of a host with a PID limit of 4096.
    struct Host {
        last: Cell<u64>,
        forks: Cell<u64>,
    }

    impl Host {
        fn new(last: u64) -> Self {
            Self {
                last: Cell::new(last),
                forks: Cell::new(0),
            }
        }

        fn fork(&self) {
            self.last.set(self.last.get() + 1);
            self.forks.set(self.forks.get() + 1);
        }

        fn read(&self, path: &str) -> io::Result<String> {
            Ok(match path {
                "/proc/stat" => format!("processes {}\n", self.forks.get()),
                "/proc/loadavg" => "0 0 0 1/10 0".into(),
                "/proc/sys/kernel/pid_max" => "4096".into(),
                CURSOR => self.last.get().to_string(),
                _ => panic!("unexpected sample"),
            })
        }
    }

    fn entries(pids: &[u32]) -> Vec<Entry> {
        pids.iter()
            .map(|&pid| Entry {
                identity: Some(pid.into()),
                ..Entry::unidentified(pid)
            })
            .collect()
    }

    // A census of session 7, whose leader is dead. `listed` is /proc in the
    // first pass, and before and after the walk.
    fn sweep(
        host: &Host,
        listed: [&[u32]; 3],
        mut inspect: impl FnMut(u32) -> Seen<u32>,
    ) -> (io::Result<bool>, Vec<u32>) {
        let mut sent = Vec::new();
        let round = Cell::new(0);
        let result = census(
            7,
            &mut HashSet::new(),
            ordered_lists(
                || Ok(entries(listed[round.replace(round.get() + 1)])),
                |path| host.read(path),
            ),
            |entry, _| {
                Ok(match entry.pid {
                    7 => Seen::NewlyDead,
                    pid => inspect(pid),
                })
            },
            || Ok(()),
            |pid| {
                sent.push(pid);
                Ok(())
            },
        );
        (result, sent)
    }

    #[test]
    fn unrelated_exits_in_each_second_pass_do_not_block_verification() {
        for round in 0..3 {
            let host = Host::new(1000);
            let mut checked = Vec::new();
            // 1006 starts after the walk.
            let listed: [&[u32]; 3] = [&[7, 9], &[7, 9, 1001], &[7, 9, 1003, 1006]];
            let (empty, sent) = sweep(&host, listed, |pid| {
                checked.push(pid);
                // Launches go on during both passes. Each new process exits
                // before its inspection, is a zombie by then, or stays.
                if pid == 9 || (pid < 1005 && host.last.get() == u64::from(pid)) {
                    host.fork();
                }
                match (pid + round) % 3 {
                    _ if pid == 9 => Seen::Outside,
                    0 => Seen::Missing,
                    1 => Seen::NewlyDead,
                    _ => Seen::Outside,
                }
            });
            assert!(empty.unwrap());
            assert!(sent.is_empty());
            assert_eq!(checked, [9, 1001, 1001, 1002, 1003, 1004, 1005, 1003, 1006]);
        }
    }

    #[test]
    fn a_member_that_forks_before_each_inspection_is_found() {
        for left in [|| Seen::Missing, || Seen::NewlyDead, || Seen::Outside] {
            let host = Host::new(1000);
            // Each parent forks, then exits or calls setsid before its
            // inspection. An unrelated launch takes the PID in between.
            let listed: [&[u32]; 3] = [&[7, 9], &[7, 1002], &[7, 1006]];
            let (empty, sent) = sweep(&host, listed, |pid| match pid {
                9 | 1002 | 1004 => {
                    if pid == 9 || host.last.get() == u64::from(pid) {
                        host.fork();
                        host.fork();
                    }
                    left()
                }
                1006 => Seen::Live(pid),
                _ => Seen::Missing,
            });
            assert!(!empty.unwrap());
            assert_eq!(sent, [1006]);
        }
    }

    #[test]
    fn a_child_that_the_cursor_does_not_tell_is_found_or_leaves_a_gap() {
        for (last, child) in [
            // Reserved before the first sample, visible after the first list.
            (1000, 1000),
            // Chosen with set_tid.
            (1000, 500),
            // After a wrap. Failed launches brought the cursor back.
            (3998, 301),
        ] {
            for before in [true, false] {
                let (with, without): (&[u32], &[u32]) = (&[7, child], &[7]);
                let listed = if before {
                    [&[7, 9], with, with]
                } else {
                    [&[7, 9], without, with]
                };
                let run = |seen: fn(u32) -> Seen<u32>| {
                    let host = Host::new(last);
                    sweep(&host, listed, |pid| {
                        if pid == 9 {
                            host.forks.set(1);
                            return Seen::Missing;
                        }
                        assert_eq!(pid, child);
                        seen(pid)
                    })
                };
                let (empty, sent) = run(Seen::Live);
                assert!(!empty.unwrap());
                assert_eq!(sent, [child]);
                // It can have forked again before it left.
                for left in [|_| Seen::Missing, |_| Seen::NewlyDead, |_| Seen::Outside] {
                    assert!(run(left).0.is_err());
                }
                assert!(run(|_| Seen::Inherited).0.unwrap());
            }
        }
    }

    #[test]
    fn a_child_at_a_pid_that_the_walk_has_passed_is_found() {
        let host = Host::new(1000);
        let mut visits = 0;
        // 1002 takes 1001 with set_tid after its inspection, and exits.
        let (empty, sent) = sweep(&host, [&[7, 9], &[7], &[7, 1001]], |pid| {
            match pid {
                9 => {
                    host.fork();
                    host.fork();
                }
                1001 => visits += 1,
                _ => assert_eq!(pid, 1002),
            }
            if visits == 2 {
                Seen::Live(pid)
            } else {
                Seen::Missing
            }
        });
        assert!(!empty.unwrap());
        assert_eq!(sent, [1001]);
    }

    #[test]
    fn a_failed_sample_signals_members_but_proves_nothing() {
        for live in [true, false] {
            let mut sent = Vec::new();
            let result = census(
                7,
                &mut HashSet::new(),
                ordered_lists(|| Ok(entries(&[7])), |_| Err(io::Error::other("sample"))),
                |entry, _| {
                    Ok(if live {
                        Seen::Live(entry.pid)
                    } else {
                        Seen::NewlyDead
                    })
                },
                || Ok(()),
                |pid| {
                    sent.push(pid);
                    Ok(())
                },
            );
            if live {
                assert!(!result.unwrap());
                assert_eq!(sent, [7]);
            } else {
                assert_eq!(result.unwrap_err().to_string(), "sample");
            }
        }
    }

    #[test]
    fn closing_count_includes_launches_that_hide_the_wrap() {
        let host = Host::new(3998);
        let reads = RefCell::new(Vec::new());
        let read = |path: &str| {
            let text = host.read(path);
            match path {
                "/proc/stat" => reads.borrow_mut().push("forks"),
                CURSOR => {
                    reads.borrow_mut().push("cursor");
                    // The launches after the third reading go a whole lap.
                    if reads.borrow().len() == 4 {
                        host.forks.set(host.forks.get() + 3699);
                    }
                }
                _ => {}
            }
            text
        };
        let mut lists = ordered_lists(|| Ok(Vec::new()), read);
        assert!(lists().unwrap().walked_after.is_none());
        host.fork();
        let walked: Vec<_> = lists().unwrap().rest.collect();
        assert_eq!(walked.len(), 2);
        assert_eq!(walked[0].as_ref().unwrap().pid, 3999);
        assert!(walked[1].is_err());
        assert_eq!(
            *reads.borrow(),
            ["forks", "cursor", "cursor", "cursor", "cursor", "forks"]
        );
    }

    #[test]
    fn a_wrap_invalidates_the_empty_walk() {
        // 9 forks 3999 before its inspection. 3999 forks again and exits
        // before its own: into 4000, or into 301 after a wrap.
        for (last, forks, clean) in [(301, 2, false), (4000, 5000, false), (4000, 2, true)] {
            let host = Host::new(3998);
            let (result, _) = sweep(&host, [&[7, 9], &[7], &[7]], |pid| {
                match pid {
                    9 => host.fork(),
                    3999 => {
                        host.last.set(last);
                        host.forks.set(forks);
                    }
                    _ => assert_eq!(pid, 4000),
                }
                Seen::Missing
            });
            assert_eq!(matches!(result, Ok(true)), clean);
        }
    }
}
