//! What ties a process to a run where its environment does not name it (hgl-ai#6097).
//!
//! An environment that may not be read is no evidence: a program that closes itself to
//! others has one, and so has all outside the sandbox of whoever looks. `.run.known` has
//! each process that was found to be of the run, from before the adaptor gets its prompt.
//! It stays known when it changes its limits, its environment or its parent. Others are of
//! the run if they descend from a known one, are in a group or session that one leads, or
//! are in the slice of one that is cap. Where only the number of a known one is left, it can
//! have been another's since: that holds the checkout, and no signal is sent for it.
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
    fn name(line: &[u8]) -> Option<&[u8]> {
        let begin = line.iter().position(|b| *b == b'(')? + 1;
        let end = line.iter().rposition(|b| *b == b')')?;
        line.get(begin..end)
    }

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
    /// The processes of the run that this look found alive.
    alive: BTreeSet<Proc>,
}

impl<'a> Look<'a> {
    fn new(read: Read<'a>) -> Self {
        Self {
            read,
            seen: BTreeMap::new(),
            alive: BTreeSet::new(),
        }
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

    /// Whether `one` descends from the process that has the number `top`.
    fn below(&mut self, one: Stat, top: i32) -> Result<bool> {
        let mut at = one;
        let mut passed = BTreeSet::new();
        while passed.insert(at.proc.pid) {
            if at.parent == top {
                return Ok(true);
            }
            let Some(next) = self.stat(at.parent)? else {
                break;
            };
            at = next;
        }
        Ok(false)
    }

    /// Whether it is there now, whatever was read before.
    fn there(&mut self, proc: Proc) -> Result<bool> {
        self.seen.remove(&proc.pid);
        Ok(self.stat(proc.pid)?.is_some_and(|now| now.proc == proc))
    }

    /// The names on the path of its cgroup.
    fn cgroup(&self, pid: i32) -> Result<Vec<String>> {
        let text = self.file(pid, "cgroup")?.unwrap_or_default();
        let text = String::from_utf8_lossy(&text);
        Ok(text.trim().split('/').map(str::to_owned).collect())
    }
}

/// Whether something ties a process to the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Tie {
    No,
    /// Only by the number of a known process that is gone.
    Unsure,
    Yes,
}

/// What a look adds to the processes that were found by themselves.
pub(super) struct Tied {
    pub(super) procs: Vec<(Proc, Bound)>,
    /// Whether another one may be of the run.
    pub(super) unsure: bool,
}

/// What of a run can be seen before it is recorded.
pub(super) enum Begun {
    No,
    /// Cap has made the session of its command.
    Session(Proc),
    Adaptor(Proc),
}

/// How far the command of `cap` has come. `adaptor` is the name of its program.
pub(super) fn begun(cap: i32, adaptor: &str, read: Read) -> Result<Begun> {
    // The kernel keeps this much of a name.
    let name = &adaptor.as_bytes()[..adaptor.len().min(15)];
    let mut look = Look::new(read);
    let mut begun = Begun::No;
    for entry in std::fs::read_dir("/proc")? {
        let Some(pid) = entry?.file_name().to_str().and_then(|s| s.parse().ok()) else {
            continue;
        };
        let Some(line) = look.file(pid, "stat")? else {
            continue;
        };
        let one = Stat::parse(pid, &line).context("in-use")?;
        let named = Stat::name(&line) == Some(name);
        if !(named || one.session == pid) || !look.below(one, cap)? {
            continue;
        }
        if named {
            return Ok(Begun::Adaptor(one.proc));
        }
        begun = Begun::Session(one.proc);
    }
    Ok(begun)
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

    /// Whether the process that has or had this number is a known one.
    fn led(&self, look: &mut Look, pid: i32) -> Result<Tie> {
        if look.alive.iter().any(|p| p.pid == pid) {
            return Ok(Tie::Yes);
        }
        if !self.members.iter().any(|p| p.pid == pid) {
            return Ok(Tie::No);
        }
        Ok(match look.stat(pid)? {
            Some(now) if self.has(&now.proc) => Tie::Yes,
            Some(_) => Tie::No,
            // A known one had the number, and another one can have had it since.
            None => Tie::Unsure,
        })
    }

    /// Whether the group or session with this number is of the run. No process gets the
    /// number of one that there is, so who has it leads it.
    fn made(&self, look: &mut Look, number: i32) -> Result<Tie> {
        let tie = self.led(look, number)?;
        if tie != Tie::Unsure {
            return Ok(tie);
        }
        // Its leader is gone. A live process of the run in it has been there since then.
        for member in look.alive.clone() {
            let member = look.stat(member.pid)?.filter(|now| now.proc == member);
            if member.is_some_and(|m| m.group == number || m.session == number) {
                return Ok(Tie::Yes);
            }
        }
        Ok(tie)
    }

    /// Record a process that was found alive, and the slice that a cap of the run made
    /// where it is in one.
    fn add(&mut self, look: &mut Look, proc: Proc) -> Result<()> {
        self.members.insert(proc);
        let mut slices = Vec::new();
        for name in look.cgroup(proc.pid)? {
            let level = name
                .strip_suffix(".slice")
                .and_then(|n| n.rsplit('-').next());
            let number = level
                .and_then(|level| level.strip_prefix("hgl_ai_cap_"))
                .and_then(|id| id.split('_').next()?.parse::<i32>().ok());
            // The cap itself, and not one that only had its number.
            let cap = look.alive.iter().find(|p| Some(p.pid) == number).copied();
            if let Some(cap) = cap
                && look.there(cap)?
            {
                slices.push(name);
            }
        }
        // The cgroup was read by number, so it is this one's only if it is still there.
        if look.there(proc)? {
            self.slices.extend(slices);
        }
        Ok(())
    }

    /// Whether a process that this one descends from is known.
    fn descends(&self, look: &mut Look, mut at: Stat) -> Result<Tie> {
        let mut passed = BTreeSet::new();
        while at.parent > 0 {
            let tie = self.led(look, at.parent)?;
            if tie == Tie::Yes {
                return Ok(tie);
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
                Some(again) if again.proc != at.proc => return Ok(Tie::No),
                // `/proc` hides that parent, as `hidepid` does with those of other accounts.
                // Nothing tells what it descends from.
                Some(again) if again.parent == ended => return Ok(tie),
                Some(again) => at = again,
                None => return Ok(Tie::No),
            }
        }
        Ok(Tie::No)
    }

    fn ties(&self, look: &mut Look, proc: Proc) -> Result<Tie> {
        let Some(one) = look.stat(proc.pid)?.filter(|one| one.proc == proc) else {
            return Ok(Tie::No);
        };
        let mut tie = self.made(look, one.group)?;
        if tie != Tie::Yes {
            tie = tie.max(self.made(look, one.session)?);
        }
        if tie != Tie::Yes && !self.slices.is_empty() {
            let cgroup = look.cgroup(proc.pid)?;
            if cgroup.iter().any(|name| self.slices.contains(name)) {
                tie = Tie::Yes;
            }
        }
        if tie != Tie::Yes {
            tie = tie.max(self.descends(look, one)?);
        }
        Ok(tie)
    }

    /// Those of `rest` that are tied to the run, whose `found` processes are alive. All are
    /// recorded before this returns, so before any signal can take a tie away.
    pub(super) fn extend(
        mut self,
        path: &Path,
        found: impl Iterator<Item = Proc>,
        mut rest: Vec<(Proc, Bound)>,
        read: Read,
    ) -> Result<Tied> {
        let saved = self.clone();
        let mut look = Look::new(read);
        // First all of them: the slice of one names the number of another.
        look.alive.extend(found);
        for proc in look.alive.clone() {
            self.add(&mut look, proc)?;
        }
        let mut procs = Vec::new();
        let unsure = loop {
            let before = rest.len();
            let mut unsure = false;
            let mut left = Vec::new();
            for (proc, bound) in rest {
                let tie = self.ties(&mut look, proc)?;
                if tie == Tie::Yes {
                    look.alive.insert(proc);
                    self.add(&mut look, proc)?;
                    procs.push((proc, bound));
                } else {
                    unsure |= tie == Tie::Unsure && !bound.exited();
                    left.push((proc, bound));
                }
            }
            rest = left;
            // One that was tied now can tie others.
            if rest.len() == before {
                break unsure;
            }
        };
        if self != saved {
            super::replace(&path.with_extension(FILE), &serde_json::to_vec(&self)?)?;
        }
        Ok(Tied { procs, unsure })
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

/// How a process is tied where `known` are recorded and `alive` of them were found.
#[cfg(test)]
fn tie(known: &Known, alive: &[i32], read: Read, pid: i32) -> Result<Tie> {
    let mut look = Look::new(read);
    look.alive = alive.iter().map(|pid| started(*pid)).collect();
    known.ties(&mut look, started(pid))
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
    let of = known(&[30, 40]);
    let ties = |of: &Known, alive: &[i32], pid| tie(of, alive, &read, pid).unwrap();
    assert_eq!([41, 42, 43].map(|pid| ties(&of, &[40], pid)), [Tie::Yes; 3]);
    assert_eq!([60, 70].map(|pid| ties(&of, &[40], pid)), [Tie::No; 2]);
    // A later process that has the number of a known one leads its own group.
    let mut reused = of.clone();
    reused.members = [Proc { pid: 40, token: 7 }].into();
    assert_eq!(ties(&reused, &[], 43), Tie::No);
}

/// Another process can have had the number of a known one, led the group and ended.
#[test]
fn a_group_whose_leader_is_gone_is_of_the_run_only_by_a_live_member() {
    let rows = [
        (1, 0, 1, 1, "init.scope"),
        (50, 1, 30, 30, "a.service"),
        (51, 1, 51, 30, "a.service"),
    ];
    let read = table(&rows);
    assert_eq!(tie(&known(&[30]), &[], &read, 50).unwrap(), Tie::Unsure);
    let both = known(&[30, 51]);
    assert_eq!(tie(&both, &[51], &read, 50).unwrap(), Tie::Yes);
}

#[test]
fn a_failed_look_at_a_parent_is_no_absence_and_no_depth_is_too_much() {
    let mut rows: Vec<_> = (100..1100)
        .map(|pid| (pid, pid - 1, pid, pid, "a.service"))
        .collect();
    rows.push((99, 1, 99, 99, "a.service"));
    let read = table(&rows);
    let of = known(&[99]);
    assert_eq!(tie(&of, &[99], &read, 1099).unwrap(), Tie::Yes);
    let failing = |path: &Path| {
        if path.starts_with("/proc/500") {
            return Err(io::Error::from_raw_os_error(libc::EMFILE));
        }
        read(path)
    };
    let failed = tie(&of, &[99], &failing, 1099);
    assert_eq!(failed.unwrap_err().to_string(), "in-use");
}

#[test]
fn a_parent_that_proc_hides_fails_nothing_and_its_number_is_no_proof() {
    let rows = [(41, 40, 41, 41, "a.service"), (42, 41, 42, 42, "a.service")];
    let absent = table(&rows);
    let refused =
        |path: &Path| absent(path).map_err(|_| io::Error::from(io::ErrorKind::PermissionDenied));
    let reads: [Read; 2] = [&absent, &refused];
    for read in reads {
        assert_eq!(tie(&known(&[30]), &[], read, 42).unwrap(), Tie::No);
        assert_eq!(tie(&known(&[40]), &[], read, 42).unwrap(), Tie::Unsure);
        assert_eq!(tie(&known(&[40]), &[40], read, 42).unwrap(), Tie::Yes);
    }
}

#[test]
fn a_slice_is_of_the_run_by_its_whole_name_and_a_live_cap() {
    let rows = [
        (1, 0, 1, 1, "init.scope"),
        (30, 1, 30, 10, "bridge.service"),
        (40, 30, 40, 40, "app-hgl_ai_cap_30_1_763.slice/run-1.scope"),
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
    look.alive = [started(30), started(40)].into();
    let mut of = known(&[30]);
    of.add(&mut look, started(40)).unwrap();
    let own = ["app-hgl_ai_cap_30_1_763.slice".into()].into();
    assert_eq!(of.slices, own);
    assert_eq!(tie(&of, &[], &read, 41).unwrap(), Tie::Yes);
    assert_eq!(tie(&of, &[], &read, 42).unwrap(), Tie::No);

    // A member in the slice of another cap teaches nothing by the number of a known one: not
    // where that is not alive, and not where another process has it now.
    for alive in [
        vec![started(42)],
        vec![started(42), Proc { pid: 30, token: 7 }],
    ] {
        let mut look = Look::new(&read);
        look.alive = alive.into_iter().collect();
        of.add(&mut look, started(42)).unwrap();
        assert_eq!(of.slices, own);
    }
    // And nothing is learned by the number of a member that ended before the read.
    let mut look = Look::new(&read);
    let ended = Proc { pid: 42, token: 7 };
    look.alive = [started(30), ended].into();
    of.add(&mut look, ended).unwrap();
    assert_eq!(of.slices, own);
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
