//! Host-wide admission of `hgl-ai cap` (hgl-ai#3051, docs/roles.md ROLE-17).
//!
//! A cap limits one command; nothing limited their sum. Before its command starts, a cap
//! takes a [`Share`] of the host's memory: its whole size must fit in `MemAvailable`, less
//! the host's reserve and less what the running caps may still grow to. Else it waits.
//!
//! A share is an abstract Unix socket whose name says who holds how much. Every user of
//! the host sees it in `/proc/net/unix`, it needs no directory or permission, and the
//! kernel drops it with its process. Checks are made one at a time, under a socket too.
//!
//! It fails closed: a figure that cannot be read is an error, never a free host.

use std::any::Any;
use std::collections::{HashMap, HashSet};
use std::io;
use std::os::linux::net::SocketAddrExt as _;
use std::os::unix::net::{SocketAddr, UnixDatagram};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use crate::{format_duration, format_size, procs};

/// Names the share a command runs under, for the caps it starts itself.
pub const SHARE_ENV: &str = "HGL_AI_CAP_SHARE";
/// Time between two checks of a waiting cap.
const RECHECK: Duration = Duration::from_secs(2);
/// How often a waiting cap says what it waits for.
const SAY: Duration = Duration::from_secs(60);
/// How long later caps that fit may pass a waiting one.
const PATIENCE: Duration = Duration::from_secs(300);
/// Running caps a waiting message names, the largest first.
const NAMED: usize = 5;

/// One cap, as its socket's name tells it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Entry {
    running: bool,
    bytes: u64,
    pid: u32,
    /// Tells the caps of one process apart.
    n: u32,
    /// When it asked, in milliseconds since boot.
    since: u64,
}

impl Entry {
    fn name(&self) -> String {
        let state = if self.running { "run" } else { "wait" };
        let Entry {
            bytes,
            pid,
            n,
            since,
            ..
        } = self;
        format!("{state}/{bytes}/{pid}/{n}/{since}")
    }

    fn parse(name: &str) -> Option<Entry> {
        let f: Vec<&str> = name.split('/').collect();
        let [state, bytes, pid, n, since] = f[..] else {
            return None;
        };
        Some(Entry {
            running: match state {
                "run" => true,
                "wait" => false,
                _ => return None,
            },
            bytes: bytes.parse().ok()?,
            pid: pid.parse().ok()?,
            n: n.parse().ok()?,
            since: since.parse().ok()?,
        })
    }

    fn age(&self, now: u64) -> Duration {
        Duration::from_millis(now.saturating_sub(self.since))
    }

    fn before(&self, other: &Entry) -> bool {
        (self.since, self.pid, self.n) < (other.since, other.pid, other.n)
    }
}

/// Memory of the host held for one cap until this is dropped or its process ends.
#[derive(Debug)]
pub struct Share {
    entry: Entry,
    _name: Name,
}

impl Share {
    /// The value of [`SHARE_ENV`] for the command.
    pub fn env(&self) -> String {
        self.entry.name()
    }
}

/// Why a cap waits.
#[derive(Debug)]
enum Wait {
    /// Another cap is being checked.
    Busy,
    /// The host has too little left beside the running caps.
    Memory { available: u64 },
    /// This waiting cap goes first.
    Behind(Entry),
}

/// A name of the host, given back when this is dropped.
type Name = Box<dyn Any>;
/// Takes a name; `AddrInUse` when another has it.
type Bind = dyn Fn(&str) -> io::Result<Name>;
/// Every name taken now.
type Names = dyn Fn() -> io::Result<Vec<String>>;
/// The unshared resident bytes of each of these processes' trees.
type Held = dyn Fn(&HashSet<u32>) -> HashMap<u32, u64>;

/// The host's memory, and the caps that share it.
pub struct Host {
    total: u64,
    reserve: u64,
    /// `MemAvailable`, in bytes.
    available: Box<dyn Fn() -> io::Result<u64>>,
    held: Box<Held>,
    bind: Box<Bind>,
    names: Box<Names>,
    /// Milliseconds since boot, the same for every process.
    now: Box<dyn Fn() -> u64>,
    pause: Box<dyn Fn(Duration)>,
}

impl Host {
    /// This host, keeping `reserve` bytes from the caps: by default a quarter of its
    /// memory.
    pub fn native(reserve: Option<u64>) -> io::Result<Host> {
        let total = meminfo("MemTotal:")?;
        let (bind, names) = sockets("hgl-ai-cap");
        Ok(Host {
            bind,
            names,
            total,
            reserve: reserve.unwrap_or(total / 4),
            available: Box::new(|| meminfo("MemAvailable:")),
            held: Box::new(held),
            now: Box::new(since_boot),
            pause: Box::new(std::thread::sleep),
        })
    }

    /// A host with scripted memory and caps of its own, for a process test.
    #[cfg(any(test, feature = "integration-tests"))]
    #[doc(hidden)]
    pub fn scripted(space: &str, available: u64, reserve: u64) -> Host {
        let (bind, names) = sockets(space);
        Host {
            bind,
            names,
            total: available,
            reserve,
            available: Box::new(move || Ok(available)),
            held: Box::new(|_| HashMap::new()),
            now: Box::new(since_boot),
            pause: Box::new(std::thread::sleep),
        }
    }

    /// Wait until the host can hold `bytes` more, and hold them. `inside` is the
    /// [`SHARE_ENV`] this process has: a cap within a running one of at least its size
    /// never waits, since the outer one would wait for it; later caps still count both.
    /// `say` gets a line when a wait starts, each minute of it and when it ends.
    pub fn admit(
        &self,
        bytes: u64,
        inside: Option<&str>,
        mut say: impl FnMut(String),
    ) -> io::Result<Share> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let start = (self.now)();
        let mut entry = Entry {
            running: true,
            bytes,
            pid: std::process::id(),
            n: NEXT.fetch_add(1, Ordering::Relaxed),
            since: start,
        };
        if let Some(outer) = inside.and_then(Entry::parse)
            && outer.bytes >= bytes
            && self.entries()?.contains(&outer)
        {
            return self.hold(entry);
        }
        let most = self.total.saturating_sub(self.reserve);
        if bytes > most {
            return Err(io::Error::other(format!(
                "a cap of {} never fits this host: it has {} and keeps {} back (limits.cap_reserve_gib), so the largest is {}",
                format_size(bytes),
                format_size(self.total),
                format_size(self.reserve),
                format_size(most),
            )));
        }
        entry.running = false;
        let mut queued = None;
        let mut said: Option<u64> = None;
        loop {
            let why = match self.check(entry)? {
                Ok(share) => {
                    if said.is_some() {
                        let waited = Duration::from_secs((self.now)().saturating_sub(start) / 1000);
                        say(format!(
                            "the host has room; waited {}, which --time does not count",
                            format_duration(waited)
                        ));
                    }
                    return Ok(share);
                }
                Err(why) => why,
            };
            if queued.is_none() {
                queued = Some((self.bind)(&entry.name())?);
            }
            let now = (self.now)();
            // A check in progress takes milliseconds: worth a line only if it lasts.
            let due = match said {
                None => !matches!(why, Wait::Busy) || entry.age(now) >= SAY,
                Some(at) => now.saturating_sub(at) >= SAY.as_millis() as u64,
            };
            if due {
                said = Some(now);
                say(self.explain(&entry, &why, now)?);
            }
            (self.pause)(match why {
                Wait::Busy => crate::POLL,
                _ => RECHECK,
            });
        }
    }

    /// One check, and the share if the cap may run.
    fn check(&self, me: Entry) -> io::Result<Result<Share, Wait>> {
        // The process table is the slow read: skip it, and the gate, when the memory
        // available cannot hold the cap whatever the running ones may still take.
        let free = |available: u64| available.saturating_sub(self.reserve);
        let available = (self.available)()?;
        if me.bytes > free(available) {
            return Ok(Err(Wait::Memory { available }));
        }
        let _gate = match (self.bind)("gate") {
            Ok(gate) => gate,
            Err(e) if e.kind() == io::ErrorKind::AddrInUse => return Ok(Err(Wait::Busy)),
            Err(e) => return Err(e),
        };
        let (running, waiting): (Vec<_>, Vec<_>) =
            self.entries()?.into_iter().partition(|e| e.running);
        // Read what the caps hold on both sides of MemAvailable and credit the smaller:
        // it excludes only memory that was held throughout.
        let mut held = (self.held)(&pids(&running));
        let available = (self.available)()?;
        let after = (self.held)(&pids(&running));
        for (pid, bytes) in &mut held {
            *bytes = (*bytes).min(after.get(pid).copied().unwrap_or(0));
        }
        if me.bytes > free(available).saturating_sub(growth(&running, &held)) {
            return Ok(Err(Wait::Memory { available }));
        }
        // Small caps would keep a large one out for ever. One that would not fit even
        // with every running cap gone is held up by something else: it blocks nobody.
        let idle = free(available.saturating_add(held.values().sum()));
        let now = (self.now)();
        if let Some(first) = waiting
            .iter()
            .filter(|w| w.before(&me) && w.age(now) >= PATIENCE && w.bytes <= idle)
            .min_by_key(|w| (w.since, w.pid, w.n))
        {
            return Ok(Err(Wait::Behind(*first)));
        }
        self.hold(Entry {
            running: true,
            ..me
        })
        .map(Ok)
    }

    fn explain(&self, me: &Entry, why: &Wait, now: u64) -> io::Result<String> {
        let waited = Duration::from_secs(me.age(now).as_secs());
        let head = format!(
            "waiting for memory for {}: this cap needs {}",
            format_duration(waited),
            format_size(me.bytes)
        );
        Ok(match why {
            Wait::Busy => format!("{head}; another cap is being checked"),
            Wait::Behind(w) => format!(
                "{head}; the {} cap of pid {} has waited {} and goes first",
                format_size(w.bytes),
                w.pid,
                format_duration(Duration::from_secs(w.age(now).as_secs()))
            ),
            Wait::Memory { available } => {
                let mut largest = self.entries()?;
                largest.retain(|e| e.running);
                let growth = growth(&largest, &(self.held)(&pids(&largest)));
                let room = available
                    .saturating_sub(self.reserve)
                    .saturating_sub(growth);
                let count = largest.len();
                largest.sort_by_key(|e| std::cmp::Reverse(e.bytes));
                let mut names: Vec<_> = largest
                    .iter()
                    .take(NAMED)
                    .map(|e| format!("{} pid {}", format_size(e.bytes), e.pid))
                    .collect();
                if largest.len() > NAMED {
                    names.push(format!("{} more", largest.len() - NAMED));
                }
                let names = if names.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", names.join(", "))
                };
                format!(
                    "{head} and the host has room for {}: {} available, {} kept back, {} for the growth of {} running cap(s){names}",
                    format_size(room),
                    format_size(*available),
                    format_size(self.reserve),
                    format_size(growth),
                    count,
                )
            }
        })
    }

    fn hold(&self, entry: Entry) -> io::Result<Share> {
        Ok(Share {
            _name: (self.bind)(&entry.name())?,
            entry,
        })
    }

    /// Every live cap of the host, waiting or running.
    fn entries(&self) -> io::Result<Vec<Entry>> {
        (self.names)()?
            .iter()
            .filter(|name| *name != "gate")
            .map(|name| {
                Entry::parse(name).ok_or_else(|| {
                    io::Error::other(format!("cannot read the running cap {name:?}"))
                })
            })
            .collect()
    }
}

/// The names of `space`, as abstract sockets.
fn sockets(space: &str) -> (Box<Bind>, Box<Names>) {
    let prefix = format!("{space}/");
    let ours = prefix.clone();
    (
        Box::new(move |name| {
            let address = SocketAddr::from_abstract_name(format!("{prefix}{name}"))?;
            Ok(Box::new(UnixDatagram::bind_addr(&address)?))
        }),
        Box::new(move || {
            let table = std::fs::read_to_string("/proc/net/unix")?;
            Ok(parse_sockets(&table, &ours))
        }),
    )
}

/// What follows `prefix` in the abstract names of `/proc/net/unix`.
fn parse_sockets(table: &str, prefix: &str) -> Vec<String> {
    table
        .lines()
        .filter_map(|l| l.split_whitespace().nth(7)?.strip_prefix('@'))
        .filter_map(|name| Some(name.strip_prefix(prefix)?.to_owned()))
        .collect()
}

fn pids(entries: &[Entry]) -> HashSet<u32> {
    entries.iter().map(|e| e.pid).collect()
}

/// What these caps may still take: the size of each less what its tree holds.
fn growth(running: &[Entry], held: &HashMap<u32, u64>) -> u64 {
    let mut held = held.clone();
    running
        .iter()
        // Memory is credited once, also when one process has two caps.
        .map(|e| {
            e.bytes
                .saturating_sub(held.remove(&e.pid).unwrap_or_default())
        })
        .fold(0, u64::saturating_add)
}

fn meminfo(key: &str) -> io::Result<u64> {
    parse_meminfo(&std::fs::read_to_string("/proc/meminfo")?, key)
}

fn parse_meminfo(text: &str, key: &str) -> io::Result<u64> {
    text.lines()
        .find_map(|l| l.strip_prefix(key)?.trim().strip_suffix(" kB"))
        .and_then(|kb| kb.trim().parse::<u64>().ok()?.checked_mul(1024))
        .ok_or_else(|| io::Error::other(format!("/proc/meminfo has no usable {key}")))
}

/// What each root's tree holds. A process counts for the nearest root above it, so a cap
/// inside another is not credited twice. Only unshared pages count: `MemAvailable` still
/// includes most file pages. A process that cannot be read counts for nothing.
fn held(roots: &HashSet<u32>) -> HashMap<u32, u64> {
    if roots.is_empty() {
        return HashMap::new();
    }
    let parents: HashMap<u32, u32> = procs::list().into_iter().map(|p| (p.pid, p.ppid)).collect();
    // SAFETY: sysconf has no preconditions.
    let page = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).unwrap_or(4096);
    let mut out = HashMap::new();
    for &pid in parents.keys() {
        let Some(root) = nearest(pid, roots, &parents) else {
            continue;
        };
        let pages = crate::read_limited(format!("/proc/{pid}/statm"), crate::SMALL_READ)
            .ok()
            .and_then(|t| unshared(&t))
            .unwrap_or(0);
        *out.entry(root).or_default() += pages * page;
    }
    out
}

fn nearest(pid: u32, roots: &HashSet<u32>, parents: &HashMap<u32, u32>) -> Option<u32> {
    let mut at = pid;
    // Bounded: pids reused while the table was read could form a loop.
    for _ in 0..parents.len() {
        if roots.contains(&at) {
            return Some(at);
        }
        at = *parents.get(&at)?;
    }
    None
}

/// Resident less shared pages of a `/proc/<pid>/statm` line.
fn unshared(statm: &str) -> Option<u64> {
    let mut f = statm.split_whitespace().skip(1);
    let resident: u64 = f.next()?.parse().ok()?;
    Some(resident.saturating_sub(f.next()?.parse().ok()?))
}

fn since_boot() -> u64 {
    let mut t = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: CLOCK_MONOTONIC is supported and `t` is writable.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut t) };
    t.tv_sec as u64 * 1000 + t.tv_nsec as u64 / 1_000_000
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    const G: u64 = 1 << 30;

    /// Hosts of one test share its memory, clock and names.
    struct Lab {
        names: Rc<RefCell<HashSet<String>>>,
        available: Rc<Cell<u64>>,
        held: Rc<RefCell<HashMap<u32, u64>>>,
        now: Rc<Cell<u64>>,
    }

    impl Lab {
        fn new(available: u64) -> Lab {
            Lab {
                names: Rc::default(),
                available: Rc::new(Cell::new(available * G)),
                held: Rc::default(),
                now: Rc::new(Cell::new(1_000_000)),
            }
        }

        /// A caller; `pause` runs in place of each pause, with its number from 1.
        fn host(&self, pause: impl Fn(u32) + 'static) -> Host {
            let (available, held, now) =
                (self.available.clone(), self.held.clone(), self.now.clone());
            let clock = self.now.clone();
            let (taken, listed) = (self.names.clone(), self.names.clone());
            let pauses = Cell::new(0);
            Host {
                bind: Box::new(move |name| {
                    if !taken.borrow_mut().insert(name.into()) {
                        return Err(io::ErrorKind::AddrInUse.into());
                    }
                    Ok(Box::new(Taken(taken.clone(), name.into())))
                }),
                names: Box::new(move || Ok(listed.borrow().iter().cloned().collect())),
                total: 100 * G,
                reserve: 20 * G,
                available: Box::new(move || Ok(available.get())),
                held: Box::new(move |_| held.borrow().clone()),
                now: Box::new(move || now.get()),
                pause: Box::new(move |d| {
                    clock.set(clock.get() + d.as_millis() as u64);
                    pauses.set(pauses.get() + 1);
                    pause(pauses.get());
                }),
            }
        }

        fn never(&self) -> Host {
            self.host(|_| panic!("waited"))
        }

        /// A cap that asked `age` ago and still waits.
        fn waiter(&self, gib: u64, age: Duration) -> Share {
            self.never()
                .hold(Entry {
                    running: false,
                    bytes: gib * G,
                    pid: 1,
                    n: 0,
                    since: self.now.get() - age.as_millis() as u64,
                })
                .unwrap()
        }
    }

    struct Taken(Rc<RefCell<HashSet<String>>>, String);

    impl Drop for Taken {
        fn drop(&mut self) {
            self.0.borrow_mut().remove(&self.1);
        }
    }

    fn silent(line: String) {
        panic!("said {line}");
    }

    #[test]
    fn a_cap_that_does_not_fit_beside_another_waits_until_it_ends() {
        let lab = Lab::new(90);
        // 70 for caps: 40 and 40 do not fit together.
        let first = lab.never().admit(40 * G, None, silent).unwrap();
        let first = RefCell::new(Some(first));
        let host = lab.host(move |n| {
            if n == 40 {
                drop(first.borrow_mut().take().expect("still running"));
            }
            assert!(n <= 40, "waits though the first cap ended");
        });
        let mut said = Vec::new();
        let second = host.admit(40 * G, None, |l| said.push(l)).unwrap();
        assert_eq!(second.entry.bytes, 40 * G);
        let me = std::process::id();
        assert_eq!(
            said,
            [
                format!(
                    "waiting for memory for 0s: this cap needs 40G and the host has room for 30G: 90G available, 20G kept back, 40G for the growth of 1 running cap(s) (40G pid {me})"
                ),
                format!(
                    "waiting for memory for 1m: this cap needs 40G and the host has room for 30G: 90G available, 20G kept back, 40G for the growth of 1 running cap(s) (40G pid {me})"
                ),
                "the host has room; waited 80s, which --time does not count".into(),
            ]
        );
    }

    #[test]
    fn caps_that_fit_together_run_together() {
        let lab = Lab::new(90);
        let _first = lab.never().admit(40 * G, None, silent).unwrap();
        let _second = lab.never().admit(30 * G, None, silent).unwrap();
        assert_eq!(lab.never().entries().unwrap().len(), 2);
    }

    #[test]
    fn a_running_cap_is_charged_what_it_does_not_hold_yet() {
        let lab = Lab::new(90);
        let _first = lab.never().admit(40 * G, None, silent).unwrap();
        // It took 30 of its 40: MemAvailable shows those, and 10 are still to come.
        lab.available.set(60 * G);
        lab.held.borrow_mut().insert(std::process::id(), 30 * G);
        let me = Entry {
            running: false,
            bytes: 30 * G,
            pid: 2,
            n: 0,
            since: 0,
        };
        assert!(lab.never().check(me).unwrap().is_ok());
        let more = Entry {
            bytes: 30 * G + 1,
            ..me
        };
        assert!(matches!(
            lab.never().check(more).unwrap(),
            Err(Wait::Memory { .. })
        ));
    }

    #[test]
    fn a_cap_inside_a_running_one_never_waits_for_it() {
        let lab = Lab::new(90);
        let outer = lab.never().admit(60 * G, None, silent).unwrap();
        let env = outer.env();
        let inner = lab.never().admit(60 * G, Some(&env), silent).unwrap();
        // Both count for others.
        assert_eq!(lab.never().entries().unwrap().len(), 2);
        drop(inner);
        // A larger one, or one whose outer cap has ended, asks like any other.
        let entry = |bytes| Entry {
            running: false,
            bytes,
            pid: 2,
            n: 0,
            since: 0,
        };
        assert!(lab.never().check(entry(61 * G)).unwrap().is_err());
        drop(outer);
        let _other = lab.never().admit(60 * G, None, silent).unwrap();
        let host = lab.host(|_| panic!("waits"));
        let waits = std::panic::AssertUnwindSafe(|| host.admit(60 * G, Some(&env), |_| ()));
        assert!(std::panic::catch_unwind(waits).is_err());
    }

    #[test]
    fn a_cap_that_waited_long_goes_before_later_ones() {
        let lab = Lab::new(90);
        let _running = lab.never().admit(40 * G, None, silent).unwrap();
        lab.available.set(60 * G);
        lab.held.borrow_mut().insert(std::process::id(), 30 * G);
        let small = Entry {
            running: false,
            bytes: 4 * G,
            pid: 2,
            n: 0,
            since: lab.now.get(),
        };
        // 40 now, 70 with the running cap gone.
        let refused = |gib, age| {
            let _waiter = lab.waiter(gib, age);
            match lab.never().check(small).unwrap() {
                Ok(_) => false,
                Err(Wait::Behind(w)) => w.bytes == gib * G,
                Err(why) => panic!("{why:?}"),
            }
        };
        assert!(refused(70, PATIENCE));
        assert!(!refused(70, PATIENCE - Duration::from_millis(1)));
        // Not the caps' doing: later ones need not wait for it.
        assert!(!refused(71, PATIENCE));
        // The running cap took all of its 40: 5 are free now, 45 with it gone.
        lab.available.set(25 * G);
        lab.held.borrow_mut().insert(std::process::id(), 40 * G);
        assert!(refused(45, PATIENCE));
        assert!(!refused(46, PATIENCE));
    }

    #[test]
    fn one_check_at_a_time() {
        let lab = Lab::new(90);
        let gate = RefCell::new(Some((lab.never().bind)("gate").unwrap()));
        let host = lab.host(move |n| {
            assert!(n <= 3);
            if n == 3 {
                gate.borrow_mut().take();
            }
        });
        // A short wait for another check is not worth a line.
        host.admit(G, None, silent).unwrap();
    }

    #[test]
    fn a_cap_no_host_state_can_hold_is_refused() {
        let lab = Lab::new(90);
        let e = lab.never().admit(81 * G, None, silent).unwrap_err();
        assert_eq!(
            e.to_string(),
            "a cap of 81G never fits this host: it has 100G and keeps 20G back (limits.cap_reserve_gib), so the largest is 80G"
        );
    }

    #[test]
    fn an_unreadable_host_admits_nothing() {
        let lab = Lab::new(90);
        let mut host = lab.never();
        host.available = Box::new(|| Err(io::Error::other("no figure")));
        assert_eq!(
            host.admit(G, None, silent).unwrap_err().to_string(),
            "no figure"
        );
        let _stray = (lab.never().bind)("run/many").unwrap();
        let e = lab.never().admit(G, None, silent).unwrap_err();
        assert_eq!(e.to_string(), "cannot read the running cap \"run/many\"");
    }

    #[test]
    fn host_figures() {
        let text = "MemTotal:  100 kB\nMemAvailable:   40 kB\nHugePages_Total: 3\n";
        assert_eq!(parse_meminfo(text, "MemAvailable:").unwrap(), 40 << 10);
        assert!(parse_meminfo(text, "HugePages_Total:").is_err());
        assert!(parse_meminfo(text, "MemFree:").is_err());
        assert_eq!(unshared("900 50 20 1 0 30 0"), Some(30));
        assert_eq!(unshared("900"), None);
        let table = "Num RefCount Protocol Flags Type St Inode Path\n\
            0: 00000002 00000000 00000000 0002 01 42 @x/run/5/7/0/9\n\
            0: 00000002 00000000 00000000 0002 01 43 @x/gate\n\
            0: 00000002 00000000 00000000 0002 01 44 @xy/run/5/7/0/9\n\
            0: 00000002 00000000 00000000 0002 01 45 /x/run/5/7/0/9\n\
            0: 00000002 00000000 00000000 0002 01 46\n";
        assert_eq!(parse_sockets(table, "x/"), ["run/5/7/0/9", "gate"]);
        let entry = Entry::parse("run/5/7/0/9").unwrap();
        assert_eq!((entry.running, entry.bytes, entry.pid), (true, 5, 7));
        assert_eq!(entry.name(), "run/5/7/0/9");
        assert_eq!(Entry::parse("run/5/7/0"), None);
    }

    #[test]
    fn a_process_counts_for_the_nearest_cap_above_it() {
        // 1 - 10 (cap) - 11 - 20 (cap inside) - 21; 30 is apart; 40 and 41 form a loop.
        let parents = [
            (10, 1),
            (11, 10),
            (20, 11),
            (21, 20),
            (30, 1),
            (40, 41),
            (41, 40),
        ]
        .into();
        let roots = [10, 20].into();
        let of = |pid| nearest(pid, &roots, &parents);
        assert_eq!(
            [10, 11, 20, 21, 30, 40].map(of),
            [Some(10), Some(10), Some(20), Some(20), None, None]
        );
        let me = std::process::id();
        assert!(held(&[me].into())[&me] > 0);
    }
}
