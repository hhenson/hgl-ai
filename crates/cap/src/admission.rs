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
//! A cap inside an admitted one takes no share and never waits, which could be for the
//! outer one: the outer cap's slice holds them all to its size ([`crate::run_admitted`]).
//! It holds a name for the outer cap's share, which so lasts until the last of them ends.
//!
//! It fails closed: a figure that cannot be read is an error, never a free host.

use std::any::Any;
use std::io;
use std::os::linux::net::SocketAddrExt as _;
use std::os::unix::net::{SocketAddr, UnixDatagram};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use crate::{Admitted, SLICED, cap_level, format_duration, format_size};

/// Time between two checks of a waiting cap.
const RECHECK: Duration = Duration::from_secs(2);
/// How long what a cap holds is watched before it counts: the kernel renews that figure
/// every 2 s, so memory just freed would count as held and as available.
const SETTLE: Duration = Duration::from_secs(4);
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

    /// Pids are reused, and a slice can outlive its cap: the time tells them apart.
    fn id(&self) -> String {
        format!("{}_{}_{}", self.pid, self.n, self.since)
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
    /// What [`crate::run_admitted`] needs of it.
    pub fn admitted(&self) -> Admitted {
        Admitted {
            share: self.entry.name(),
            id: self.entry.id(),
        }
    }
}

/// A running cap's share, held by a cap inside it until this is dropped or its process
/// ends, also when the outer cap ends first.
pub struct Inside {
    _name: Name,
}

/// Why a cap waits.
#[derive(Debug)]
enum Wait {
    /// Another cap is being checked.
    Busy,
    /// The host has too little left beside the running caps.
    Memory { available: u64 },
    /// There is room if the figures of the last seconds hold.
    Settling,
    /// This waiting cap goes first.
    Behind(Entry),
}

/// What one check read.
struct Seen {
    at: u64,
    available: u64,
    held: Vec<(Entry, u64)>,
}

/// A name of the host, given back when this is dropped.
type Name = Box<dyn Any>;
/// Takes a name; `AddrInUse` when another has it.
type Bind = dyn Fn(&str) -> io::Result<Name>;
/// Every name taken now.
type Names = dyn Fn() -> io::Result<Vec<String>>;
/// What the tree of each running cap holds.
type Held = dyn Fn(&[Entry]) -> Vec<u64>;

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

    /// A host with scripted memory and caps of its own, for a process test. It checks
    /// again without a pause.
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
            held: Box::new(|running| vec![0; running.len()]),
            now: Box::new(since_boot),
            pause: Box::new(|_| ()),
        }
    }

    /// Hold the share of the running cap this process is in, if its caps are held to that
    /// one's size: `share` and `slice` are its [`crate::SHARE_ENV`] and
    /// [`crate::SLICE_ENV`]. A turn or a step started inside a cap has a slice elsewhere,
    /// and its caps ask like any other.
    pub fn join(&self, share: Option<&str>, slice: Option<&str>) -> io::Result<Option<Inside>> {
        let Some(share) = share else {
            return Ok(None);
        };
        let (name, sliced) = match share.strip_suffix(SLICED) {
            Some(name) => (name, true),
            None => (share, false),
        };
        let Some(outer) = Entry::parse(name).filter(|e| e.running) else {
            return Ok(None);
        };
        let level = cap_level(&outer.id());
        let within = !sliced
            || slice
                .and_then(|s| s.strip_suffix(".slice"))
                .is_some_and(|s| s.split('-').any(|l| l == level));
        if !within {
            return Ok(None);
        }
        // Under the gate no cap is admitted between the two steps, so the share is never
        // seen free if the outer cap ends there.
        let _gate = loop {
            match self.gate()? {
                Some(gate) => break gate,
                None => (self.pause)(crate::POLL),
            }
        };
        if !self.entries()?.contains(&outer) {
            return Ok(None);
        }
        let name = format!("{INSIDE}{name}/{}/{}", std::process::id(), next());
        Ok(Some(Inside {
            _name: (self.bind)(&name)?,
        }))
    }

    /// The right to check and take shares; `None` while another has it.
    fn gate(&self) -> io::Result<Option<Name>> {
        match (self.bind)("gate") {
            Ok(gate) => Ok(Some(gate)),
            Err(e) if e.kind() == io::ErrorKind::AddrInUse => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Wait until the host can hold `bytes` more, and hold them. `say` gets a line when a
    /// wait starts, each minute of it and when it ends.
    pub fn admit(&self, bytes: u64, mut say: impl FnMut(String)) -> io::Result<Share> {
        let start = (self.now)();
        let entry = Entry {
            running: false,
            bytes,
            pid: std::process::id(),
            n: next(),
            since: start,
        };
        let most = self.total.saturating_sub(self.reserve);
        if bytes > most {
            return Err(io::Error::other(format!(
                "a cap of {} never fits this host: it has {} and keeps {} back (limits.cap_reserve_gib), so the largest is {}",
                format_size(bytes),
                format_size(self.total),
                format_size(self.reserve),
                largest(most),
            )));
        }
        let mut queued = None;
        let mut said: Option<u64> = None;
        let mut seen = Vec::new();
        loop {
            let why = match self.check(entry, &mut seen)? {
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
            // These take milliseconds and seconds: worth a line only if they last.
            let due = match said {
                None => !matches!(why, Wait::Busy | Wait::Settling) || entry.age(now) >= SAY,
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

    /// One check, and the share if the cap may run. `seen` has what its earlier checks read.
    fn check(&self, me: Entry, seen: &mut Vec<Seen>) -> io::Result<Result<Share, Wait>> {
        // No need of the gate when the memory available cannot hold the cap whatever the
        // running ones may still take.
        let free = |available: u64| available.saturating_sub(self.reserve);
        let available = (self.available)()?;
        if me.bytes > free(available) {
            return Ok(Err(Wait::Memory { available }));
        }
        let Some(_gate) = self.gate()? else {
            return Ok(Err(Wait::Busy));
        };
        let (running, waiting): (Vec<_>, Vec<_>) =
            self.entries()?.into_iter().partition(|e| e.running);
        let held = (self.held)(&running);
        let available = (self.available)()?;
        let now = (self.now)();
        let room = |available, held: &[u64]| free(available).saturating_sub(growth(&running, held));
        seen.push(Seen {
            at: now,
            available,
            held: running.iter().copied().zip(held.iter().copied()).collect(),
        });
        if me.bytes > room(available, &held) {
            return Ok(Err(Wait::Memory { available }));
        }
        let charged_in_full = room(available, &vec![0; running.len()]);
        if me.bytes > charged_in_full
            && settled(seen, &running, now).is_none_or(|(a, h)| me.bytes > room(a, &h))
        {
            return Ok(Err(Wait::Settling));
        }
        // Small caps would keep a large one out for ever. One that would not fit even
        // with every running cap gone is held up by something else: it blocks nobody.
        let idle = free(available.saturating_add(held.iter().sum()));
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
            Wait::Settling => {
                format!("{head}; what the running caps hold keeps changing")
            }
            Wait::Behind(w) => format!(
                "{head}; the {} cap of pid {} has waited {} and goes first",
                format_size(w.bytes),
                w.pid,
                format_duration(Duration::from_secs(w.age(now).as_secs()))
            ),
            Wait::Memory { available } => {
                let mut largest = self.entries()?;
                largest.retain(|e| e.running);
                let growth = growth(&largest, &(self.held)(&largest));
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

    /// Every live cap of the host, waiting or running. A running one is live as long as
    /// a cap inside it is, and counts once.
    fn entries(&self) -> io::Result<Vec<Entry>> {
        let mut entries = Vec::new();
        for name in (self.names)()? {
            if name == "gate" {
                continue;
            }
            // The outer cap's name, then the inner's pid and number.
            let outer = name
                .strip_prefix(INSIDE)
                .and_then(|n| n.rsplitn(3, '/').nth(2));
            let entry = Entry::parse(outer.unwrap_or(&name))
                .ok_or_else(|| io::Error::other(format!("cannot read the running cap {name:?}")))?;
            if !entries.contains(&entry) {
                entries.push(entry);
            }
        }
        Ok(entries)
    }
}

/// Starts the name a cap inside another holds.
const INSIDE: &str = "in/";

/// Tells the caps of one process apart.
fn next() -> u32 {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Anonymous bytes in the slice of each cap. The kernel counts a page once, however many
/// processes share it, and leaves out file pages, most of which `MemAvailable` includes.
/// The figure can be 2 s old ([`SETTLE`]). 0 where there is no slice: such a cap is
/// charged in full.
fn held(running: &[Entry]) -> Vec<u64> {
    let ids: Vec<String> = running.iter().map(Entry::id).collect();
    crate::cap_slices_anon(&ids)
        .into_iter()
        .map(Option::unwrap_or_default)
        .collect()
}

/// What the slice of this [`crate::SHARE_ENV`] holds, for a process test; `None` if it is
/// not found.
#[cfg(feature = "integration-tests")]
#[doc(hidden)]
pub fn credit(share: &str) -> Option<u64> {
    let entry = Entry::parse(share.strip_suffix(SLICED)?)?;
    crate::cap_slices_anon(&[entry.id()])[0]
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
            let table = std::fs::read("/proc/net/unix")?;
            Ok(parse_sockets(&table, &ours))
        }),
    )
}

/// What follows `prefix` in the abstract names of `/proc/net/unix`. Other programs' names
/// may hold any bytes.
fn parse_sockets(table: &[u8], prefix: &str) -> Vec<String> {
    table
        .split(|b| *b == b'\n')
        .filter_map(|line| {
            let name = line
                .split(|b| *b == b' ')
                .filter(|field| !field.is_empty())
                .nth(7)?;
            let ours = name.strip_prefix(b"@")?.strip_prefix(prefix.as_bytes())?;
            Some(String::from_utf8_lossy(ours).into_owned())
        })
        .collect()
}

/// The least that was available, and the least each cap held, at every check of the last
/// [`SETTLE`]; `None` until the checks go back that far. Memory a cap freed since is not
/// yet available at the first of them, and memory it freed before is not held at the last.
fn settled(seen: &mut Vec<Seen>, running: &[Entry], now: u64) -> Option<(u64, Vec<u64>)> {
    let first = seen
        .iter()
        .rposition(|s| now.saturating_sub(s.at) >= SETTLE.as_millis() as u64)?;
    seen.drain(..first);
    let available = seen.iter().map(|s| s.available).min()?;
    let least = |e: &Entry| {
        let held = |s: &Seen| s.held.iter().find(|(o, _)| o == e).map_or(0, |(_, h)| *h);
        seen.iter().map(held).min().unwrap_or(0)
    };
    Some((available, running.iter().map(least).collect()))
}

/// What these caps may still take: the size of each less what it holds.
fn growth(running: &[Entry], held: &[u64]) -> u64 {
    running
        .iter()
        .zip(held)
        .map(|(e, held)| e.bytes.saturating_sub(*held))
        .fold(0, u64::saturating_add)
}

/// The largest size a cap can ask for within `bytes`, as it can be asked for:
/// [`format_size`] rounds up.
fn largest(bytes: u64) -> String {
    match (bytes >> 30, bytes >> 20) {
        (0, 0) => "none".into(),
        (0, mib) => format!("{mib}M"),
        (gib, _) => format!("{gib}G"),
    }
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
    use std::collections::HashSet;
    use std::rc::Rc;

    const G: u64 = 1 << 30;

    /// Hosts of one test share its memory, clock and names.
    struct Lab {
        names: Rc<RefCell<HashSet<String>>>,
        available: Rc<Cell<u64>>,
        /// What each running cap holds.
        held: Rc<Cell<u64>>,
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
                held: Box::new(move |running| vec![held.get(); running.len()]),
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

        /// What a caller read [`SETTLE`] ago, when all was as it is now.
        fn seen(&self) -> Vec<Seen> {
            let mut running = self.never().entries().unwrap();
            running.retain(|e| e.running);
            vec![Seen {
                at: self.now.get() - SETTLE.as_millis() as u64,
                available: self.available.get(),
                held: running.iter().map(|e| (*e, self.held.get())).collect(),
            }]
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

    fn running(gib: u64) -> Entry {
        Entry {
            running: true,
            bytes: gib * G,
            pid: 1,
            n: 0,
            since: 0,
        }
    }

    fn silent(line: String) {
        panic!("said {line}");
    }

    #[test]
    fn a_cap_that_does_not_fit_beside_another_waits_until_it_ends() {
        let lab = Lab::new(90);
        // 70 for caps: 40 and 40 do not fit together.
        let first = lab.never().admit(40 * G, silent).unwrap();
        let first = RefCell::new(Some(first));
        let host = lab.host(move |n| {
            if n == 40 {
                drop(first.borrow_mut().take().expect("still running"));
            }
            assert!(n <= 40, "waits though the first cap ended");
        });
        let mut said = Vec::new();
        let second = host.admit(40 * G, |l| said.push(l)).unwrap();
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
        let _first = lab.never().admit(40 * G, silent).unwrap();
        let _second = lab.never().admit(30 * G, silent).unwrap();
        assert_eq!(lab.never().entries().unwrap().len(), 2);
    }

    #[test]
    fn a_running_cap_is_charged_what_it_does_not_hold_yet() {
        let lab = Lab::new(90);
        let _first = lab.never().admit(40 * G, silent).unwrap();
        // It took 30 of its 40: MemAvailable shows those, and 10 are still to come.
        lab.available.set(60 * G);
        lab.held.set(30 * G);
        let me = Entry {
            running: false,
            bytes: 30 * G,
            pid: 2,
            n: 0,
            since: 0,
        };
        assert!(lab.never().check(me, &mut lab.seen()).unwrap().is_ok());
        let more = Entry {
            bytes: 30 * G + 1,
            ..me
        };
        assert!(matches!(
            lab.never().check(more, &mut lab.seen()).unwrap(),
            Err(Wait::Memory { .. })
        ));
    }

    #[test]
    fn memory_a_running_cap_just_freed_is_not_counted_twice() {
        // The running cap frees the 30 it held, and may take them again. MemAvailable
        // shows that at once, what it holds only 2 s later.
        let lab = Lab::new(60);
        let first = RefCell::new(Some(lab.never().hold(running(40)).unwrap()));
        lab.held.set(30 * G);
        let (available, held) = (lab.available.clone(), lab.held.clone());
        let host = lab.host(move |n| match n {
            5 => available.set(90 * G),
            6 => held.set(0),
            13 => drop(first.borrow_mut().take()),
            _ => assert!(n < 13, "waits though the first cap ended"),
        });
        // Room for 30 before and after, and for 60 by the late figure.
        let mut said = Vec::new();
        let _second = host.admit(35 * G, |l| said.push(l)).unwrap();
        assert!(said[1].contains("waited 26s"), "{said:?}");
    }

    #[test]
    fn what_a_running_cap_holds_counts_once_it_was_watched() {
        let lab = Lab::new(60);
        let _first = lab.never().hold(running(40)).unwrap();
        lab.held.set(30 * G);
        // Charged in full there is no room: two more checks, and nothing said.
        let pauses = Rc::new(Cell::new(0));
        let count = pauses.clone();
        let _second = lab
            .host(move |n| count.set(n))
            .admit(30 * G, silent)
            .unwrap();
        assert_eq!(pauses.get(), 2);
    }

    #[test]
    fn caps_inside_a_running_one_are_held_to_it_and_need_no_share() {
        let lab = Lab::new(90);
        let host = lab.never();
        let outer = host.admit(60 * G, silent).unwrap();
        let Admitted { share, id } = outer.admitted();
        let sliced = format!("{share}{SLICED}");
        let slice = |level: &str| format!("app-hgl_ai_turn_x-{level}.slice");
        let own = slice(&cap_level(&id));
        let inside =
            |share: &str, slice: Option<&str>| host.join(Some(share), slice).unwrap().is_some();
        assert!(inside(&sliced, Some(&own)));
        // A recorded command's slice inside it, too.
        assert!(inside(
            &sliced,
            Some(&slice(&format!("{}-hgl_ai_rec_0", cap_level(&id))))
        ));
        // A turn started in the cap has a slice of its own, beside it.
        assert!(!inside(&sliced, Some("app-hgl_ai_turn_y.slice")));
        assert!(!inside(
            &sliced,
            Some(&slice(&format!("{}1", cap_level(&id))))
        ));
        assert!(!inside(&sliced, None));
        // The watchdog of a cap without a slice counts its whole tree.
        assert!(inside(&share, None));
        assert!(!inside("nonsense", None));
        assert!(host.join(None, Some(&own)).unwrap().is_none());
        drop(outer);
        assert!(!inside(&sliced, Some(&own)));
        assert!(!inside(&share, None));
    }

    #[test]
    fn a_share_lasts_until_the_last_cap_inside_ends() {
        let lab = Lab::new(90);
        let host = lab.never();
        let outer = host.admit(60 * G, silent).unwrap();
        let share = outer.admitted().share;
        let join = || host.join(Some(&share), None).unwrap().expect("still held");
        let (first, second) = (join(), join());
        // One share, however many hold it.
        assert_eq!(host.entries().unwrap(), [Entry::parse(&share).unwrap()]);
        drop(outer);
        drop(first);
        let third = join();
        drop(second);
        let third = RefCell::new(Some(third));
        let waits = lab.host(move |n| {
            assert!(n <= 3);
            if n == 3 {
                third.borrow_mut().take();
            }
        });
        let mut said = 0;
        let _next = waits.admit(60 * G, |_| said += 1).unwrap();
        assert_eq!(said, 2);
        assert!(host.join(Some(&share), None).unwrap().is_none());
    }

    #[test]
    fn a_reused_pid_does_not_find_an_earlier_slice() {
        let old = Entry::parse("run/1/7/0/100").unwrap();
        let new = Entry::parse("run/1/7/0/200").unwrap();
        assert_ne!(cap_level(&old.id()), cap_level(&new.id()));
    }

    #[test]
    fn joining_waits_for_a_check_in_progress() {
        let lab = Lab::new(90);
        let outer = lab.never().admit(60 * G, silent).unwrap();
        let share = outer.admitted().share;
        let gate = RefCell::new(lab.never().gate().unwrap());
        let host = lab.host(move |n| {
            assert!(n <= 2);
            if n == 2 {
                gate.borrow_mut().take();
            }
        });
        assert!(host.join(Some(&share), None).unwrap().is_some());
    }

    #[test]
    fn a_cap_that_waited_long_goes_before_later_ones() {
        let lab = Lab::new(90);
        let _running = lab.never().admit(40 * G, silent).unwrap();
        lab.available.set(60 * G);
        lab.held.set(30 * G);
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
            match lab.never().check(small, &mut lab.seen()).unwrap() {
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
        lab.held.set(40 * G);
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
        host.admit(G, silent).unwrap();
    }

    #[test]
    fn a_cap_no_host_state_can_hold_is_refused() {
        let lab = Lab::new(90);
        let e = lab.never().admit(81 * G, silent).unwrap_err();
        assert_eq!(
            e.to_string(),
            "a cap of 81G never fits this host: it has 100G and keeps 20G back (limits.cap_reserve_gib), so the largest is 80G"
        );
    }

    #[test]
    fn the_largest_cap_named_is_one_that_fits() {
        for (bytes, named) in [
            (80 * G, "80G"),
            (63 * G + G / 2, "63G"),
            (1025 * G, "1025G"),
            (G - 1, "1023M"),
            (1 << 20, "1M"),
        ] {
            assert_eq!(largest(bytes), named);
            assert!(crate::parse_size(named).unwrap() <= bytes);
        }
        assert_eq!(largest((1 << 20) - 1), "none");
    }

    #[test]
    fn an_unreadable_host_admits_nothing() {
        let lab = Lab::new(90);
        let mut host = lab.never();
        host.available = Box::new(|| Err(io::Error::other("no figure")));
        assert_eq!(host.admit(G, silent).unwrap_err().to_string(), "no figure");
        let _stray = (lab.never().bind)("run/many").unwrap();
        let e = lab.never().admit(G, silent).unwrap_err();
        assert_eq!(e.to_string(), "cannot read the running cap \"run/many\"");
    }

    #[test]
    fn host_figures() {
        let text = "MemTotal:  100 kB\nMemAvailable:   40 kB\nHugePages_Total: 3\n";
        assert_eq!(parse_meminfo(text, "MemAvailable:").unwrap(), 40 << 10);
        assert!(parse_meminfo(text, "HugePages_Total:").is_err());
        assert!(parse_meminfo(text, "MemFree:").is_err());
        let table = b"Num RefCount Protocol Flags Type St Inode Path\n\
            0: 00000002 00000000 00000000 0002 01 42 @x/run/5/7/0/9\n\
            0: 00000002 00000000 00000000 0002 01 43 @x/gate\n\
            0: 00000002 00000000 00000000 0002 01 44 @xy/run/5/7/0/9\n\
            0: 00000002 00000000 00000000 0002 01 45 /x/run/5/7/0/9\n\
            0: 00000002 00000000 00000000 0002 01 46\n\
            0: 00000002 00000000 00000000 0002 01 47 @other/\xff\xfe\n";
        assert_eq!(parse_sockets(table, "x/"), ["run/5/7/0/9", "gate"]);
        let entry = Entry::parse("run/5/7/0/9").unwrap();
        assert_eq!((entry.running, entry.bytes, entry.pid), (true, 5, 7));
        assert_eq!(entry.name(), "run/5/7/0/9");
        assert_eq!(Entry::parse("run/5/7/0"), None);
    }
}
