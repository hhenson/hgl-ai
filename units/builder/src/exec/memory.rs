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
/// How often a cgroup may show no nonce that is known. One look can come while its process
/// starts a program and has no environment. After that nobody can say whose memory it is.
const LOOKS: u32 = 3;

/// Whose a process is, by its nonce.
#[derive(Clone, Copy, PartialEq)]
enum Whose {
    Own,
    /// Another command's of this builder.
    Other,
    Unknown,
}

/// The cgroups of one recorded command: those right below the slice of its builder's
/// commands that hold a process with its nonce. The caps that it starts have their own.
pub(super) struct Groups {
    root: PathBuf,
    slice: String,
    nonce: String,
    /// The records of the builder's commands, each named by its nonce.
    records: PathBuf,
    dir: Option<PathBuf>,
    own: BTreeSet<PathBuf>,
    /// Those proven to be another command's.
    others: BTreeSet<PathBuf>,
    /// The looks at each one that is neither yet.
    unknown: BTreeMap<PathBuf, u32>,
    /// One stayed unknown. It may be the command's, so no sum is known to be whole.
    lost: bool,
}

impl Groups {
    pub fn new(root: PathBuf, slice: &str, nonce: &str, records: PathBuf) -> Self {
        Self {
            root,
            slice: slice.to_owned(),
            nonce: nonce.to_owned(),
            records,
            dir: None,
            own: BTreeSet::new(),
            others: BTreeSet::new(),
            unknown: BTreeMap::new(),
            lost: false,
        }
    }

    /// What the command holds now. `None` where that is not known.
    fn held(&mut self) -> Option<u64> {
        let mut nonces = vec![self.nonce.clone()];
        nonces.extend(recorded(&self.records));
        let nonces: Vec<_> = nonces.iter().map(String::as_str).collect();
        self.held_by(|pid| match container::carried(pid, &nonces) {
            Some(0) => Whose::Own,
            Some(_) => Whose::Other,
            None => Whose::Unknown,
        })
    }

    fn held_by(&mut self, whose: impl Fn(u32) -> Whose) -> Option<u64> {
        if self.lost {
            return None;
        }
        if self.dir.is_none() {
            self.dir = container::cgroups(&self.root, |name| name == self.slice)
                .ok()?
                .pop();
        }
        let mut whole = true;
        for entry in std::fs::read_dir(self.dir.as_ref()?).ok()?.flatten() {
            let group = entry.path();
            if !entry.file_type().is_ok_and(|t| t.is_dir())
                || self.own.contains(&group)
                || self.others.contains(&group)
            {
                continue;
            }
            let found: Vec<_> = processes(&group).into_iter().map(&whose).collect();
            if found.contains(&Whose::Own) {
                self.own.insert(group);
            } else if found.contains(&Whose::Other) {
                self.others.insert(group);
            } else if !found.is_empty() {
                whole = false;
                let looks = self.unknown.entry(group).or_default();
                *looks += 1;
                self.lost |= *looks >= LOOKS;
            }
        }
        if !whole || self.own.is_empty() {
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

    /// The highest of what `read` finds that it holds while there is a `next` reading.
    fn highest(
        &mut self,
        next: impl FnMut() -> bool,
        mut read: impl FnMut(&mut Self) -> Option<u64>,
    ) -> Option<u64> {
        let most = highest(next, || read(self));
        most.filter(|_| !self.lost)
    }
}

/// The nonces of the commands that have a record in `dir`.
fn recorded(dir: &Path) -> Vec<String> {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    let nonce = |entry: std::fs::DirEntry| {
        let name = entry.file_name();
        let nonce = name.to_str()?.strip_suffix(".json")?;
        container::valid_nonce(nonce).then(|| nonce.to_owned())
    };
    entries.filter_map(nonce).collect()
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
                groups.highest(next, Groups::held)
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

    use Whose::{Other, Own, Unknown};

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

    fn step(root: &Path) -> Groups {
        Groups::new(root.to_owned(), SLICE, "", root.join("records"))
    }

    #[test]
    fn a_step_holds_the_anonymous_and_shared_memory_of_its_own_cgroups() {
        let root = tempfile::tempdir().unwrap();
        let mut step = step(root.path());
        let whose = |pid| if pid < 20 { Own } else { Other };
        assert_eq!(step.held_by(whose), None, "no slice yet");
        group(root.path(), "run-2.scope", "20\n", 1000, 1000);
        assert_eq!(step.held_by(whose), None, "none of its own yet");
        let first = group(root.path(), "run-1.scope", "10\n", 40, 2);
        assert_eq!(step.held_by(whose), Some(42));
        // A cap that the step started, whose processes are one level down.
        let nested = group(root.path(), "cap.slice", "", 300, 0);
        group(root.path(), "cap.slice/run-3.scope", "11\n", 300, 0);
        assert_eq!(step.held_by(whose), Some(342));
        std::fs::remove_dir_all(nested).unwrap();
        assert_eq!(step.held_by(whose), Some(42));
        // What was proven once holds when a process has another environment.
        for _ in 0..=LOOKS {
            assert_eq!(step.held_by(|_| Unknown), Some(42));
        }
        std::fs::write(first.join("memory.stat"), "anon 1\n").unwrap();
        assert_eq!(step.held_by(whose), None, "half a reading is none");
    }

    /// The step's first scope shows no nonce, and one of a cap that it started does.
    #[test]
    fn a_cgroup_that_may_be_the_steps_leaves_no_partial_sum() {
        for looks in [LOOKS - 1, LOOKS] {
            let root = tempfile::tempdir().unwrap();
            let mut step = step(root.path());
            let first = group(root.path(), "run-1.scope", "", 40, 2);
            group(root.path(), "run-2.scope", "11\n", 300, 0);
            let nested = |pid| if pid == 11 { Own } else { Unknown };
            // One without a process holds nobody up.
            for _ in 0..=LOOKS {
                assert_eq!(step.held_by(nested), Some(300));
            }
            std::fs::write(first.join("cgroup.procs"), "10\n").unwrap();
            for _ in 0..looks {
                assert_eq!(step.held_by(nested), None);
            }
            // It shows the nonce now: too late, if readings without it went on for long.
            let known = (looks < LOOKS).then_some(342);
            assert_eq!(step.held_by(|_| Own), known);
            assert_eq!(step.lost, known.is_none());
        }
    }

    /// The readings from before a cgroup was lost were enough for a peak.
    #[test]
    fn a_step_with_a_lost_cgroup_has_no_peak() {
        for unknown in [0, LOOKS] {
            let root = tempfile::tempdir().unwrap();
            let mut step = step(root.path());
            group(root.path(), "run-2.scope", "11\n", 300, 0);
            let mut readings = Vec::new();
            let mut left = LEAST + unknown;
            let next = || {
                if left == unknown {
                    group(root.path(), "run-1.scope", "10\n", 40, 2);
                }
                left = left.wrapping_sub(1);
                left != u32::MAX
            };
            let peak = step.highest(next, |step| {
                let held = step.held_by(|pid| if pid == 11 { Own } else { Unknown });
                readings.push(held);
                held
            });
            let mut expected = vec![Some(300); LEAST as usize];
            expected.resize((LEAST + unknown) as usize, None);
            assert_eq!(readings, expected);
            assert_eq!(peak, (unknown == 0).then_some(300));
        }
    }

    #[test]
    fn the_records_name_the_builders_commands() {
        let dir = tempfile::tempdir().unwrap();
        assert!(recorded(&dir.path().join("none")).is_empty());
        let nonce = "0123456789abcdef".repeat(2);
        for name in [format!("{nonce}.json"), format!("{nonce}.lock")] {
            std::fs::write(dir.path().join(name), "").unwrap();
        }
        std::fs::write(dir.path().join("other.json"), "").unwrap();
        assert_eq!(recorded(dir.path()), [nonce]);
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
