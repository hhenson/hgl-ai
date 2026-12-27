//! What ties a process to a run where its environment may not be read (hgl-ai#6097).
//!
//! Such processes are always there: a program that closes itself to others, one in another
//! namespace, or all outside the sandbox of whoever looks. So being unreadable says nothing.
//! `.run.launch` names the run and the boot, the process that was launched, and each
//! unreadable one that was found to be of the run, for when its parent is gone.
use super::{Found, Proc, boot, imp::Bound};
use anyhow::{Context as _, Result, bail};
use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{self, Write as _},
    os::{fd::AsRawFd as _, unix::fs::OpenOptionsExt as _},
    path::Path,
};

pub(super) const FILE: &str = "launch";
const LAUNCH: &[u8] = b"launch ";
const TIED: &[u8] = b"tied ";
/// Parents that are looked at. Numbers can be used again meanwhile, so there is a bound.
const DEPTH: usize = 256;

/// What `/proc/PID/stat` says of a process. Any process may read it.
#[derive(Debug, Clone, Copy)]
struct Stat {
    proc: Proc,
    parent: i32,
    group: i32,
    session: i32,
}

impl Stat {
    /// The name in the line can hold spaces, parentheses and bytes that are no UTF-8.
    fn parse(line: &[u8]) -> Option<Self> {
        let pid = std::str::from_utf8(line.split(|b| *b == b' ').next()?).ok()?;
        let end = line.iter().rposition(|b| *b == b')')? + 1;
        let fields: Vec<&str> = std::str::from_utf8(&line[end..])
            .ok()?
            .split_ascii_whitespace()
            .collect();
        let number = |at: usize| fields.get(at)?.parse::<i32>().ok();
        Some(Self {
            proc: Proc {
                pid: pid.parse().ok()?,
                token: fields.get(19)?.parse().ok()?,
            },
            parent: number(1)?,
            group: number(2)?,
            session: number(3)?,
        })
    }

    fn of(pid: i32) -> Option<Self> {
        Self::parse(&fs::read(format!("/proc/{pid}/stat")).ok()?)
    }
}

fn appended(path: &Path) -> io::Result<File> {
    File::options()
        .append(true)
        .create(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(path.with_extension(FILE))
}

/// Begin the record of `run`. The hook runs in the new process before its exec, which keeps
/// the number and the start time, and fails the launch where it cannot write them.
pub(super) fn launch(
    path: &Path,
    run: &str,
) -> Result<impl FnMut() -> io::Result<()> + Send + Sync + 'static> {
    let mut file = appended(path)?;
    file.set_len(0)?;
    writeln!(file, "{run}:{}", boot()?)?;
    Ok(move || {
        let mut line = [0u8; 1024];
        let at = LAUNCH.len();
        line[..at].copy_from_slice(LAUNCH);
        // SAFETY: open, read, close and write are async-signal-safe. The path is a C
        // string, and the buffer and the file live in this closure.
        let (size, wrote) = unsafe {
            let stat = libc::open(
                c"/proc/self/stat".as_ptr(),
                libc::O_RDONLY | libc::O_CLOEXEC,
            );
            if stat < 0 {
                return Err(io::Error::last_os_error());
            }
            let n = libc::read(stat, line[at..].as_mut_ptr().cast(), line.len() - at);
            let fault = io::Error::last_os_error();
            libc::close(stat);
            if n <= 0 {
                return Err(fault);
            }
            let size = at + n as usize;
            let wrote = libc::write(file.as_raw_fd(), line.as_ptr().cast(), size);
            (size, wrote)
        };
        if wrote < 0 {
            return Err(io::Error::last_os_error());
        }
        if wrote as usize != size {
            return Err(io::ErrorKind::WriteZero.into());
        }
        Ok(())
    })
}

#[derive(Debug, Default)]
struct Record {
    launch: Option<Stat>,
    tied: BTreeSet<Proc>,
}

impl Record {
    /// Empty where the record is of another run or boot, or of a role that kept none.
    fn read(path: &Path, run: &str) -> Result<Self> {
        let text = match fs::read(path.with_extension(FILE)) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e).context("the launch of an earlier run"),
        };
        let mut lines = text.split(|b| *b == b'\n');
        let mut record = Self::default();
        if lines.next() != Some(format!("{run}:{}", boot()?).as_bytes()) {
            return Ok(record);
        }
        for line in lines {
            if let Some(stat) = line.strip_prefix(LAUNCH) {
                record.launch = Stat::parse(stat);
            } else if let Some(tied) = line.strip_prefix(TIED) {
                let tied = std::str::from_utf8(tied)?;
                let (pid, token) = tied.split_once(' ').context("a tied process")?;
                record.tied.insert(Proc {
                    pid: pid.parse()?,
                    token: token.parse()?,
                });
            }
        }
        Ok(record)
    }

    /// The groups and sessions that only processes of the run are in: the one that the
    /// launched process leads, and those that its `members` made since.
    fn groups(
        &self,
        members: &[Stat],
        own: Option<Stat>,
        see: &dyn Fn(i32) -> Option<Stat>,
    ) -> BTreeSet<i32> {
        let Some(launch) = self.launch else {
            return BTreeSet::new();
        };
        let mut groups: BTreeSet<i32> = members.iter().flat_map(|m| [m.group, m.session]).collect();
        // Another process has the number now, so the group has ended.
        if see(launch.proc.pid).is_none_or(|now| now.proc == launch.proc) {
            groups.insert(launch.proc.pid);
        }
        // The run began in the session of its role, which other processes are in too.
        groups.remove(&launch.session);
        if launch.group != launch.proc.pid {
            groups.remove(&launch.group);
        }
        if let Some(own) = own {
            groups.remove(&own.group);
            groups.remove(&own.session);
        }
        groups.retain(|group| *group > 1);
        groups
    }

    /// Whether the cgroup is in the slice that cap made for this run (`units/cap/src/lib.rs`,
    /// `cap_level`). The launched process is cap, whose number the slice's name begins with.
    /// Nothing that the run starts leaves the slice by a new session or a lost parent.
    fn holds(&self, cgroup: &str) -> bool {
        self.launch.is_some_and(|launch| {
            let level = format!("-hgl_ai_cap_{}_", launch.proc.pid);
            cgroup.split('/').any(|part| part.contains(&level))
        })
    }

    /// Whether `one` or a process that it descends from is known to be of the run, or is in
    /// one of its `groups`.
    fn descends(
        &self,
        one: Stat,
        members: &[Stat],
        groups: &BTreeSet<i32>,
        see: &dyn Fn(i32) -> Option<Stat>,
    ) -> bool {
        let of_run = |s: &Stat| {
            self.tied.contains(&s.proc)
                || self.launch.is_some_and(|launch| launch.proc == s.proc)
                || members.iter().any(|m| m.proc == s.proc)
                || groups.contains(&s.group)
                || groups.contains(&s.session)
        };
        std::iter::successors(Some(one), |s| see(s.parent))
            .take(DEPTH)
            .any(|s| of_run(&s))
    }
}

/// Those of `dark`, whose environment may not be read, that something ties to `run`.
/// `found` are the processes known to be of it.
pub(super) fn tied(
    path: &Path,
    run: &str,
    dark: Vec<(Proc, Bound)>,
    found: &Found,
) -> Result<Found> {
    let mut record = Record::read(path, run)?;
    let see = Stat::of;
    let members: Vec<Stat> = found
        .keys()
        .filter_map(|p| see(p.pid).filter(|s| s.proc == *p))
        .collect();
    let own = see(std::process::id() as i32);
    let groups = record.groups(&members, own, &see);
    let mut tied = Found::new();
    for (proc, bound) in dark {
        let cgroup = fs::read_to_string(format!("/proc/{}/cgroup", proc.pid));
        let (Some(one), Ok(cgroup)) = (see(proc.pid).filter(|s| s.proc == proc), cgroup) else {
            // Both can be read of any process, so this look failed and says nothing.
            if bound.exited() {
                continue;
            }
            bail!("in-use");
        };
        if !record.holds(&cgroup) && !record.descends(one, &members, &groups, &see) {
            continue;
        }
        // Before any signal: the end of its parent can take the tie away.
        if record.tied.insert(proc) {
            let mut line = TIED.to_vec();
            writeln!(line, "{} {}", proc.pid, proc.token)?;
            appended(path)?.write_all(&line)?;
        }
        if !bound.gone() {
            tied.insert(proc, bound);
        }
    }
    Ok(tied)
}

#[cfg(test)]
fn stat(pid: i32, parent: i32, group: i32, session: i32) -> Stat {
    let token = pid as u64 * 10;
    Stat {
        proc: Proc { pid, token },
        parent,
        group,
        session,
    }
}

/// A run that role 20 of session 10 launched as 30.
#[cfg(test)]
fn launched() -> Record {
    Record {
        launch: Some(stat(30, 20, 30, 10)),
        tied: BTreeSet::new(),
    }
}

#[test]
fn an_unreadable_process_is_of_the_run_only_by_a_tie() {
    let table = [
        stat(10, 1, 10, 10),
        stat(20, 10, 10, 10),
        // A session that the run made, and a child of it in one of its own.
        stat(40, 1, 40, 40),
        stat(41, 40, 41, 41),
        // One in the launched group, whose leader is gone.
        stat(50, 1, 30, 10),
        // One of another role in the same session, and one of no role.
        stat(60, 10, 60, 10),
        stat(70, 1, 70, 70),
        // One in the run's session, with no parent of the run.
        stat(80, 1, 80, 40),
    ];
    let see = |pid: i32| table.iter().find(|s| s.proc.pid == pid).copied();
    let mut record = launched();
    let members = [see(40).unwrap()];
    let tied = |record: &Record, members: &[Stat], pid: i32| {
        let groups = record.groups(members, see(20), &see);
        record.descends(see(pid).unwrap(), members, &groups, &see)
    };
    for (pid, expected) in [(41, true), (50, true), (80, true), (60, false), (70, false)] {
        assert_eq!(tied(&record, &members, pid), expected, "{pid}");
    }
    // The run's session is known by a member alone, unless the process was recorded.
    assert!(!tied(&record, &[], 80));
    record.tied.insert(see(80).unwrap().proc);
    assert!(tied(&record, &[], 80));
    // A role that kept no record: only a parent tells.
    let none = Record::default();
    assert!(tied(&none, &members, 41));
    assert!(!tied(&none, &members, 50));
}

#[test]
fn a_group_whose_number_another_process_has_is_not_the_run_s() {
    let record = launched();
    let mut other = stat(30, 1, 30, 30);
    assert!(record.groups(&[], None, &|_| Some(other)).contains(&30));
    other.proc.token += 1;
    assert!(record.groups(&[], None, &|_| Some(other)).is_empty());
}

#[test]
fn the_slice_of_the_launched_cap_is_the_run_s() {
    let record = launched();
    let scope = |cap: &str| format!("0::/user.slice/app.slice/app-{cap}.slice/run-1.scope\n");
    assert!(record.holds(&scope("hgl_ai_cap_30_1_763")));
    assert!(record.holds(&scope("hgl_ai_cap_30_1_763.slice/app-inner")));
    assert!(!record.holds(&scope("hgl_ai_cap_301_1_763")));
    assert!(!record.holds("0::/user.slice/app.slice/roles.service\n"));
    assert!(!Record::default().holds(&scope("hgl_ai_cap_30_1_763")));
}

#[test]
fn a_record_is_of_one_run_and_boot() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("task.run.lock");
    assert!(Record::read(&path, "run").unwrap().launch.is_none());
    let boot = boot().unwrap();
    let rest = "launch 30 (a) b) S 20 30 10 0 -1 4 0 0 0 0 0 0 0 0 20 0 1 0 300 7 8\ntied 80 800\n";
    fs::write(path.with_extension(FILE), format!("run:{boot}\n{rest}")).unwrap();
    let record = Record::read(&path, "run").unwrap();
    let launch = record.launch.unwrap();
    assert_eq!(launch.proc, stat(30, 0, 0, 0).proc);
    assert_eq!((launch.parent, launch.group, launch.session), (20, 30, 10));
    assert_eq!(record.tied, [stat(80, 0, 0, 0).proc].into());
    let other = Record::read(&path, "new").unwrap();
    assert!(other.launch.is_none() && other.tied.is_empty());
    fs::write(path.with_extension(FILE), format!("run:earlier\n{rest}")).unwrap();
    assert!(Record::read(&path, "run").unwrap().launch.is_none());
}
