//! The most memory that a step held and the kernel could not take back (hgl-ai#3068). The
//! kernel keeps no such peak: its `memory.peak` has the page cache in it, which admission
//! never sees a running step hold. So it is sampled while the step runs.
use crate::container;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::time::Duration;

const EVERY: Duration = Duration::from_millis(500);
/// Fewer readings than this say too little of a step. Its `memory.peak` counts then.
const LEAST: u32 = 4;
/// How often a cgroup with processes is looked at for the step's. One look can come while
/// its process starts a program and shows no environment.
const LOOKS: u32 = 3;

/// The cgroups of one recorded command: those right below the slice of its builder's
/// commands that hold a process with its nonce. The caps that it starts have their own.
pub(super) struct Groups {
    root: PathBuf,
    slice: String,
    nonce: String,
    dir: Option<PathBuf>,
    own: BTreeSet<PathBuf>,
    /// The looks at each other one.
    others: BTreeMap<PathBuf, u32>,
}

impl Groups {
    pub fn new(root: PathBuf, slice: &str, nonce: &str) -> Self {
        Self {
            root,
            slice: slice.to_owned(),
            nonce: nonce.to_owned(),
            dir: None,
            own: BTreeSet::new(),
            others: BTreeMap::new(),
        }
    }

    /// What the command holds now. `None` where that is not known.
    pub fn held(&mut self) -> Option<u64> {
        let nonce = self.nonce.clone();
        self.held_by(|pid| container::carries(pid, &nonce))
    }

    fn held_by(&mut self, ours: impl Fn(u32) -> bool) -> Option<u64> {
        if self.dir.is_none() {
            self.dir = container::cgroups(&self.root, |name| name == self.slice)
                .ok()?
                .pop();
        }
        for entry in std::fs::read_dir(self.dir.as_ref()?).ok()?.flatten() {
            let group = entry.path();
            let looks = self.others.get(&group).copied().unwrap_or(0);
            if !entry.file_type().is_ok_and(|t| t.is_dir())
                || looks >= LOOKS
                || self.own.contains(&group)
            {
                continue;
            }
            let processes = processes(&group);
            if processes.iter().any(|pid| ours(*pid)) {
                self.own.insert(group);
            } else if !processes.is_empty() {
                self.others.insert(group, looks + 1);
            }
        }
        if self.own.is_empty() {
            return None;
        }
        let mut sum = 0_u64;
        for group in &self.own {
            match std::fs::read_to_string(group.join("memory.stat")) {
                Ok(stat) => sum = sum.saturating_add(unreclaimable(&stat)?),
                // It has ended.
                Err(e) if gone(&e) => {}
                Err(_) => return None,
            }
        }
        Some(sum)
    }
}

fn gone(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ENODEV)
}

/// The processes in a cgroup and in those below it.
fn processes(group: &Path) -> Vec<u32> {
    let mut found = Vec::new();
    let mut open = vec![group.to_owned()];
    while let Some(dir) = open.pop() {
        let listed = std::fs::read_to_string(dir.join("cgroup.procs")).unwrap_or_default();
        found.extend(listed.lines().filter_map(|pid| pid.parse::<u32>().ok()));
        let below = std::fs::read_dir(&dir).into_iter().flatten().flatten();
        let below = below.filter(|e| e.file_type().is_ok_and(|t| t.is_dir()));
        open.extend(below.map(|e| e.path()));
    }
    found
}

/// Anonymous memory, and shared memory with the files of a tmpfs. The kernel counts the
/// latter as page cache, but has nowhere to write them.
fn unreclaimable(stat: &str) -> Option<u64> {
    let of = |name: &str| {
        let mut lines = stat.lines().filter_map(|line| line.split_once(' '));
        lines.find(|(key, _)| *key == name)?.1.parse::<u64>().ok()
    };
    Some(of("anon")?.saturating_add(of("shmem")?))
}

/// Reads until it is told to finish.
pub(super) struct Sampler {
    stop: Sender<()>,
    thread: std::thread::JoinHandle<Option<u64>>,
}

impl Sampler {
    /// `None` where no thread can start: the step runs all the same.
    pub fn start(mut groups: Groups) -> Option<Self> {
        let (stop, stopped) = channel();
        let thread = std::thread::Builder::new()
            .name("step-memory".into())
            .spawn(move || {
                let next = || stopped.recv_timeout(EVERY) == Err(RecvTimeoutError::Timeout);
                highest(next, || groups.held())
            });
        Some(Self {
            stop,
            thread: thread.ok()?,
        })
    }

    pub fn finish(self) -> Option<u64> {
        drop(self.stop);
        self.thread.join().ok().flatten()
    }
}

/// The highest of what `read` finds while there is a `next` reading.
fn highest(mut next: impl FnMut() -> bool, mut read: impl FnMut() -> Option<u64>) -> Option<u64> {
    let (mut most, mut readings) = (0, 0);
    while next() {
        if let Some(bytes) = read() {
            most = most.max(bytes);
            readings += 1;
        }
    }
    (readings >= LEAST).then_some(most)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SLICE: &str = "app-builder_1.slice";

    /// A cgroup below the slice, with one process and what its `memory.stat` says.
    fn group(root: &Path, name: &str, pid: &str, anon: u64, shmem: u64) -> PathBuf {
        let dir = root.join("app.slice").join(SLICE).join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(root.join("cgroup.controllers"), "memory").unwrap();
        std::fs::write(dir.join("cgroup.procs"), pid).unwrap();
        let file = shmem + 9000;
        let stat = format!("anon {anon}\nfile {file}\nkernel 5\nshmem {shmem}\nanon_thp 7\n");
        std::fs::write(dir.join("memory.stat"), stat).unwrap();
        dir
    }

    #[test]
    fn a_step_holds_the_anonymous_and_shared_memory_of_its_own_cgroups() {
        let root = tempfile::tempdir().unwrap();
        let mut step = Groups::new(root.path().to_owned(), SLICE, "");
        let ours = |pid| pid < 20;
        assert_eq!(step.held_by(ours), None, "no slice yet");
        let other = group(root.path(), "run-2.scope", "20\n", 1000, 1000);
        assert_eq!(step.held_by(ours), None, "none of its own yet");
        let first = group(root.path(), "run-1.scope", "10\n", 40, 2);
        assert_eq!(step.held_by(ours), Some(42));
        // A cap that the step started, whose processes are one level down.
        let nested = group(root.path(), "cap.slice", "", 300, 0);
        group(root.path(), "cap.slice/run-3.scope", "11\n", 300, 0);
        assert_eq!(step.held_by(ours), Some(342));
        std::fs::remove_dir_all(nested).unwrap();
        assert_eq!(step.held_by(ours), Some(42));
        // A cgroup stays the step's when its process has another environment.
        assert_eq!(step.held_by(|_| false), Some(42));
        assert!(!step.own.contains(&other));
        std::fs::write(first.join("memory.stat"), "anon 1\n").unwrap();
        assert_eq!(step.held_by(ours), None, "half a reading is none");
    }

    #[test]
    fn a_cgroup_is_looked_at_again_while_its_process_may_be_starting() {
        let root = tempfile::tempdir().unwrap();
        let empty = group(root.path(), "run-1.scope", "", 40, 2);
        let mut step = Groups::new(root.path().to_owned(), SLICE, "");
        for _ in 0..=LOOKS {
            assert_eq!(step.held_by(|_| true), None, "it has no process yet");
        }
        std::fs::write(empty.join("cgroup.procs"), "10\n").unwrap();
        for _ in 1..LOOKS {
            assert_eq!(step.held_by(|_| false), None);
        }
        assert_eq!(step.held_by(|_| true), Some(42));
    }

    #[test]
    fn too_few_readings_give_no_peak() {
        let peak = |readings: &[Option<u64>]| {
            let mut left = readings.len();
            let mut readings = readings.iter();
            let next = || {
                left = left.wrapping_sub(1);
                left != usize::MAX
            };
            highest(next, || *readings.next().unwrap())
        };
        assert_eq!(peak(&[]), None);
        assert_eq!(peak(&[Some(5), None, Some(9), Some(1)]), None);
        assert_eq!(peak(&[Some(5), None, Some(9), Some(1), Some(2)]), Some(9));
    }
}
