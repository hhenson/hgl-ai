//! What ties a process to a run where its environment does not name it (hgl-ai#6097).
//!
//! An environment that may not be read is no evidence: a program that closes itself to
//! others has one, and so has all outside the sandbox of whoever looks. `.run.known` has
//! each process that was found to be of the run, from the first look while the run goes on.
//! It stays known when it changes its limits, its environment or its parent. Others are of
//! the run if they descend from a known one, are in a group or session that one leads, or
//! are in the slice of one that is cap.
use super::{Proc, boot, imp::Bound};
use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::Path,
};

pub(super) const FILE: &str = "known";

/// How a file of a process is read.
type Read<'a> = &'a dyn Fn(&Path) -> io::Result<Vec<u8>>;

/// What `/proc/PID/stat` says of a process.
#[derive(Clone, Copy)]
struct Stat {
    proc: Proc,
    parent: i32,
    group: i32,
    session: i32,
}

impl Stat {
    /// The name in the line can hold spaces, parentheses and bytes that are no UTF-8.
    fn parse(pid: i32, line: &[u8]) -> Option<Self> {
        let end = line.iter().rposition(|b| *b == b')')? + 1;
        let fields = std::str::from_utf8(&line[end..]).ok()?;
        let fields: Vec<&str> = fields.split_ascii_whitespace().collect();
        let number = |at: usize| fields.get(at)?.parse::<i32>().ok();
        let token = fields.get(19)?.parse().ok()?;
        Some(Self {
            proc: Proc { pid, token },
            parent: number(1)?,
            group: number(2)?,
            session: number(3)?,
        })
    }
}

/// One look at the processes. A failed read is an error, and never an absent process. Only
/// a refused one is as absent: `hidepid` refuses what is of another account.
struct Look<'a> {
    read: Read<'a>,
    seen: BTreeMap<i32, Option<Stat>>,
}

impl<'a> Look<'a> {
    fn new(read: Read<'a>) -> Self {
        let seen = BTreeMap::new();
        Self { read, seen }
    }

    fn file(&self, pid: i32, name: &str) -> Result<Option<Vec<u8>>> {
        match (self.read)(Path::new(&format!("/proc/{pid}/{name}"))) {
            Ok(text) => Ok(Some(text)),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                ) || e.raw_os_error() == Some(libc::ESRCH) =>
            {
                Ok(None)
            }
            Err(e) => Err(anyhow::Error::new(e).context("in-use")),
        }
    }

    fn stat(&mut self, pid: i32) -> Result<Option<Stat>> {
        if let Some(stat) = self.seen.get(&pid) {
            return Ok(*stat);
        }
        let stat = match self.file(pid, "stat")? {
            Some(line) => Some(Stat::parse(pid, &line).context("in-use")?),
            None => None,
        };
        self.seen.insert(pid, stat);
        Ok(stat)
    }

    /// The names on the path of its cgroup.
    fn cgroup(&self, pid: i32) -> Result<Vec<String>> {
        let text = self.file(pid, "cgroup")?.unwrap_or_default();
        let text = String::from_utf8_lossy(&text);
        Ok(text.trim().split('/').map(str::to_owned).collect())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Known {
    run: String,
    boot: String,
    members: BTreeSet<Proc>,
    /// The whole names of the slices that a cap of the run made. A later cap with its
    /// number has another name (`units/cap/src/admission.rs`, `Entry::id`).
    slices: BTreeSet<String>,
}

impl Known {
    /// Empty where the record is of another run or boot, or there is none.
    pub(super) fn load(path: &Path, run: &str) -> Result<Self> {
        let none = Self {
            run: run.to_owned(),
            boot: boot()?,
            members: BTreeSet::new(),
            slices: BTreeSet::new(),
        };
        let known: Self = match std::fs::read(path.with_extension(FILE)) {
            Ok(text) => serde_json::from_slice(&text).context("the processes of a run")?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(none),
            Err(e) => return Err(e).context("the processes of a run"),
        };
        let same = known.run == none.run && known.boot == none.boot;
        Ok(if same { known } else { none })
    }

    pub(super) fn has(&self, proc: &Proc) -> bool {
        self.members.contains(proc)
    }

    /// Whether a known process has or had this number, and no other one has it now. No
    /// process gets the number of a group or session that there is. So where this holds
    /// for one of these, a known process led it.
    fn led(&self, look: &mut Look, pid: i32) -> Result<bool> {
        let mut known = self.members.iter().filter(|p| p.pid == pid).peekable();
        if known.peek().is_none() {
            return Ok(false);
        }
        let now = look.stat(pid)?;
        Ok(known.any(|p| now.is_none_or(|now| now.proc == *p)))
    }

    fn add(&mut self, look: &Look, proc: Proc) -> Result<()> {
        self.members.insert(proc);
        for name in look.cgroup(proc.pid)? {
            let level = name
                .strip_suffix(".slice")
                .and_then(|n| n.rsplit('-').next());
            let cap = level
                .and_then(|level| level.strip_prefix("hgl_ai_cap_"))
                .and_then(|id| id.split('_').next()?.parse::<i32>().ok());
            if cap.is_some_and(|cap| self.members.iter().any(|p| p.pid == cap)) {
                self.slices.insert(name);
            }
        }
        Ok(())
    }

    /// Whether a process that this one descends from is known.
    fn descends(&self, look: &mut Look, mut at: Stat) -> Result<bool> {
        let mut passed = BTreeSet::new();
        while at.parent > 0 {
            if self.led(look, at.parent)? {
                return Ok(true);
            }
            if let Some(next) = look.stat(at.parent)? {
                if !passed.insert(next.proc.pid) {
                    // Numbers went to other processes during the look.
                    bail!("in-use");
                }
                at = next;
                continue;
            }
            // Its parent ended meanwhile, so it has another one now.
            let ended = at.parent;
            look.seen.remove(&at.proc.pid);
            match look.stat(at.proc.pid)? {
                Some(again) if again.proc != at.proc => return Ok(false),
                // `/proc` hides that parent, as `hidepid` does with those of other accounts.
                // It is not a known one, and nothing tells what it descends from.
                Some(again) if again.parent == ended => return Ok(false),
                Some(again) => at = again,
                None => return Ok(false),
            }
        }
        Ok(false)
    }

    fn ties(&self, look: &mut Look, proc: Proc) -> Result<bool> {
        let Some(one) = look.stat(proc.pid)?.filter(|one| one.proc == proc) else {
            return Ok(false);
        };
        if self.led(look, one.group)? || self.led(look, one.session)? {
            return Ok(true);
        }
        if !self.slices.is_empty() {
            let cgroup = look.cgroup(proc.pid)?;
            if cgroup.iter().any(|name| self.slices.contains(name)) {
                return Ok(true);
            }
        }
        self.descends(look, one)
    }

    /// Those of `rest` that are tied to the run, whose `found` processes are known. All are
    /// recorded before this returns, so before any signal can take a tie away.
    pub(super) fn extend(
        mut self,
        path: &Path,
        found: impl Iterator<Item = Proc>,
        mut rest: Vec<(Proc, Bound)>,
        read: Read,
    ) -> Result<Vec<(Proc, Bound)>> {
        let saved = self.clone();
        let mut look = Look::new(read);
        // First all of them: the slice of one names the number of another.
        let found: Vec<Proc> = found.collect();
        self.members.extend(&found);
        for proc in found {
            self.add(&look, proc)?;
        }
        let mut tied = Vec::new();
        loop {
            let before = rest.len();
            let mut left = Vec::new();
            for (proc, bound) in rest {
                if self.ties(&mut look, proc)? {
                    self.add(&look, proc)?;
                    tied.push((proc, bound));
                } else {
                    left.push((proc, bound));
                }
            }
            rest = left;
            // One that was tied now can tie others.
            if rest.len() == before {
                break;
            }
        }
        if self != saved {
            super::replace(&path.with_extension(FILE), &serde_json::to_vec(&self)?)?;
        }
        Ok(tied)
    }
}

/// `/proc` of processes as (number, parent, group, session, cgroup).
#[cfg(test)]
fn table<'a>(
    rows: &'a [(i32, i32, i32, i32, &'a str)],
) -> impl Fn(&Path) -> io::Result<Vec<u8>> + 'a {
    move |path| {
        let row = rows.iter().find(|row| {
            let dir = format!("/proc/{}", row.0);
            path.parent() == Some(Path::new(&dir))
        });
        let (pid, parent, group, session, cgroup) = row.ok_or(io::ErrorKind::NotFound)?;
        if path.ends_with("cgroup") {
            return Ok(format!("0::/{cgroup}\n").into_bytes());
        }
        let start = started(*pid).token;
        let zeros = "0 ".repeat(15);
        Ok(format!("{pid} (a) b) S {parent} {group} {session} {zeros}{start} 7 8\n").into_bytes())
    }
}

#[cfg(test)]
fn started(pid: i32) -> Proc {
    let token = pid as u64 * 10;
    Proc { pid, token }
}

#[cfg(test)]
fn known(members: &[i32]) -> Known {
    Known {
        run: "run".into(),
        boot: boot().unwrap(),
        members: members.iter().map(|pid| started(*pid)).collect(),
        slices: BTreeSet::new(),
    }
}

#[test]
fn a_process_is_of_the_run_only_by_a_tie_to_a_known_one() {
    let rows = [
        (1, 0, 1, 1, "init.scope"),
        (10, 1, 10, 10, "bridge.service"),
        // A session that the known 40 leads, a grandchild in one of its own, and one in the
        // session that has lost its parent.
        (40, 1, 40, 40, "bridge.service"),
        (41, 40, 41, 41, "bridge.service"),
        (42, 41, 42, 42, "bridge.service"),
        (43, 1, 43, 40, "bridge.service"),
        // In the group of the known 30, which is gone.
        (50, 1, 30, 10, "bridge.service"),
        // Of another role in the same session and service, and of none.
        (60, 10, 60, 10, "bridge.service"),
        (70, 1, 70, 70, "other.service"),
    ];
    let read = table(&rows);
    let known = known(&[30, 40]);
    let tied = |pid: i32| known.ties(&mut Look::new(&read), started(pid)).unwrap();
    assert_eq!([41, 42, 43, 50].map(tied), [true; 4]);
    assert_eq!([60, 70].map(tied), [false; 2]);
    // A later process that has the number of a known one leads its own group.
    let mut reused = known.clone();
    reused.members = [Proc { pid: 40, token: 7 }].into();
    assert!(!reused.ties(&mut Look::new(&read), started(43)).unwrap());
}

#[test]
fn a_failed_look_at_a_parent_is_no_absence_and_no_depth_is_too_much() {
    let mut rows: Vec<_> = (100..1100)
        .map(|pid| (pid, pid - 1, pid, pid, "a.service"))
        .collect();
    rows.push((99, 1, 99, 99, "a.service"));
    let read = table(&rows);
    let known = known(&[99]);
    let last = started(1099);
    assert!(known.ties(&mut Look::new(&read), last).unwrap());
    let failing = |path: &Path| {
        if path.starts_with("/proc/500") {
            return Err(io::Error::from_raw_os_error(libc::EMFILE));
        }
        read(path)
    };
    let failed = known.ties(&mut Look::new(&failing), last);
    assert_eq!(failed.unwrap_err().to_string(), "in-use");
}

#[test]
fn a_parent_that_proc_hides_ties_nothing_and_fails_nothing() {
    let rows = [(41, 40, 41, 41, "a.service"), (42, 41, 42, 42, "a.service")];
    let absent = table(&rows);
    let refused =
        |path: &Path| absent(path).map_err(|_| io::Error::from(io::ErrorKind::PermissionDenied));
    let reads: [Read; 2] = [&absent, &refused];
    for read in reads {
        let tied = |of: &Known| of.ties(&mut Look::new(read), started(42)).unwrap();
        assert!(!tied(&known(&[30])));
        // Its number alone is known.
        assert!(tied(&known(&[40])));
    }
}

#[test]
fn a_slice_is_of_the_run_by_its_whole_name() {
    let rows = [
        (1, 0, 1, 1, "init.scope"),
        (30, 1, 30, 10, "bridge.service"),
        (40, 1, 40, 40, "app-hgl_ai_cap_30_1_763.slice/run-1.scope"),
        (
            41,
            1,
            41,
            41,
            "app-hgl_ai_cap_30_1_763.slice/app-hgl_ai_cap_30_1_763-x.slice/run-2.scope",
        ),
        // A later cap had the same number.
        (42, 1, 42, 42, "app-hgl_ai_cap_30_1_999.slice/run-3.scope"),
    ];
    let read = table(&rows);
    let mut look = Look::new(&read);
    let mut known = known(&[30]);
    known.add(&look, started(40)).unwrap();
    assert_eq!(
        known.slices,
        ["app-hgl_ai_cap_30_1_763.slice".into()].into()
    );
    assert!(known.ties(&mut look, started(41)).unwrap());
    assert!(!known.ties(&mut look, started(42)).unwrap());
}

#[test]
fn what_is_known_is_kept_whole_for_one_run_and_boot() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("task.run.lock");
    let rows = [
        (40, 1, 40, 40, "app-hgl_ai_cap_40_1_7.slice/run-1.scope"),
        (41, 40, 41, 41, "app-hgl_ai_cap_40_1_7.slice/run-1.scope"),
    ];
    let first = Known::load(&path, "run").unwrap();
    assert!(first.members.is_empty());
    let found = [started(40), started(41)].into_iter();
    first
        .extend(&path, found, Vec::new(), &table(&rows))
        .unwrap();
    let again = Known::load(&path, "run").unwrap();
    assert!(again.has(&started(40)) && again.has(&started(41)));
    assert_eq!(again.slices.len(), 1);
    assert!(Known::load(&path, "new").unwrap().members.is_empty());
    let mut other = again.clone();
    other.boot = "earlier".into();
    let text = serde_json::to_vec(&other).unwrap();
    std::fs::write(path.with_extension(FILE), text).unwrap();
    assert!(Known::load(&path, "run").unwrap().members.is_empty());
}
