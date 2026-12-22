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
//! What running caps may still grow to is judged by live counters only ([`Seen`]): a late
//! one would count memory a cap just freed as held and as available.
//!
//! A cap inside an admitted one takes no share and never waits, which could be for the
//! outer one: the outer cap's slice holds them all to its size ([`crate::run_admitted`]).
//! It holds a name for the outer cap's share, which so lasts until the last of them ends.
//! Where the outer cap has no slice, nothing holds them together once it ends: a cap
//! inside takes a share of its own at once, or is refused.
//!
//! It fails closed: a figure that cannot be read is an error, never a free host.

use std::any::Any;
use std::io;
use std::os::linux::net::SocketAddrExt as _;
use std::os::unix::net::{SocketAddr, UnixDatagram};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use crate::{Admitted, SLICED, cap_level, format_duration, format_size};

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

/// Where a new cap is ([`Host::join`]).
pub enum Nested {
    /// In no running cap that it could wait for.
    Outside,
    /// Held to the size of the cap it is in.
    Inside(Inside),
    /// In a cap without a slice: it needs a share, but must not wait for one.
    Loose,
}

/// Why a cap waits.
#[derive(Debug)]
enum Wait {
    /// Another cap is being checked.
    Busy,
    /// The host has too little left beside the running caps.
    Memory(Seen),
    /// This waiting cap goes first.
    Behind(Entry),
}

/// The host's memory, as `/proc/meminfo` has it at one moment.
#[derive(Clone, Copy, Debug)]
struct Memory {
    free: u64,
    /// `free`, and the cache the kernel can take back.
    available: u64,
}

/// The host's memory and the running caps.
#[derive(Clone, Copy, Debug)]
struct Seen {
    available: u64,
    /// The least that would be available with every running cap gone.
    idle: u64,
    /// The sizes of the running caps.
    sizes: u64,
}

impl Seen {
    /// `before` and `after` are the bytes charged to each cap's slice, read just before and
    /// just after `memory`, so that a cap that takes or frees memory meanwhile has no
    /// credit for it.
    ///
    /// A slice is charged for its cache too, which may be available already. None of it is
    /// free, so what the caps hold adds to `free` only. With much cache on the host that is
    /// less than `available`, and the caps are charged in full.
    fn new(running: &[Entry], before: &[u64], memory: Memory, after: &[u64]) -> Seen {
        let held = running
            .iter()
            .zip(before.iter().zip(after))
            .map(|(e, (b, a))| e.bytes.min(*b).min(*a))
            .fold(0, u64::saturating_add);
        Seen {
            available: memory.available,
            idle: memory.available.max(memory.free.saturating_add(held)),
            sizes: running.iter().map(|e| e.bytes).fold(0, u64::saturating_add),
        }
    }

    /// What the running caps may still take from `available`.
    fn growth(&self) -> u64 {
        self.sizes.saturating_sub(self.idle - self.available)
    }
}

/// Says that a cap waits, each minute of it, and when it ends.
struct Waiting<F> {
    /// Milliseconds since boot.
    start: u64,
    said: Option<u64>,
    say: F,
}

impl<F: FnMut(String)> Waiting<F> {
    fn new(start: u64, say: F) -> Waiting<F> {
        Waiting {
            start,
            said: None,
            say,
        }
    }

    /// Whether to say it now. Another cap's check takes milliseconds: worth a line only if
    /// it lasts.
    fn due(&self, now: u64, busy: bool) -> bool {
        match self.said {
            None => !busy || now.saturating_sub(self.start) >= SAY.as_millis() as u64,
            Some(at) => now.saturating_sub(at) >= SAY.as_millis() as u64,
        }
    }

    fn say(&mut self, now: u64, why: &str) {
        self.said = Some(now);
        let waited = self.waited(now);
        (self.say)(format!("waiting for memory for {waited}: {why}"));
    }

    fn over(&mut self, now: u64) {
        if self.said.is_some() {
            let waited = self.waited(now);
            (self.say)(format!(
                "the host has room; waited {waited}, which --time does not count"
            ));
        }
    }

    fn waited(&self, now: u64) -> String {
        format_duration(Duration::from_secs(now.saturating_sub(self.start) / 1000))
    }
}

/// A name of the host, given back when this is dropped.
type Name = Box<dyn Any>;
/// Takes a name; `AddrInUse` when another has it.
type Bind = dyn Fn(&str) -> io::Result<Name>;
/// Every name taken now.
type Names = dyn Fn() -> io::Result<Vec<String>>;
/// Reads the bytes charged to the slice of each cap, now.
type Read = Box<dyn Fn() -> Vec<u64>>;
/// Finds the slices of these caps.
type Held = dyn Fn(&[Entry]) -> Read;

/// The host's memory, and the caps that share it.
pub struct Host {
    total: u64,
    reserve: u64,
    memory: Box<dyn Fn() -> io::Result<Memory>>,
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
        let total = parse_meminfo(&meminfo()?, "MemTotal:")?;
        let (bind, names) = sockets("hgl-ai-cap");
        Ok(Host {
            bind,
            names,
            total,
            reserve: reserve.unwrap_or(total / 4),
            memory: Box::new(|| {
                let text = meminfo()?;
                Ok(Memory {
                    free: parse_meminfo(&text, "MemFree:")?,
                    available: parse_meminfo(&text, "MemAvailable:")?,
                })
            }),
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
            memory: Box::new(move || {
                Ok(Memory {
                    free: available,
                    available,
                })
            }),
            held: Box::new(|running| {
                let none = vec![0; running.len()];
                Box::new(move || none.clone())
            }),
            now: Box::new(since_boot),
            pause: Box::new(|_| ()),
        }
    }

    /// Hold the share of the running cap this process is in, if its caps are held to that
    /// one's size: `share` and `slice` are its [`crate::SHARE_ENV`] and
    /// [`crate::SLICE_ENV`]. A turn or a step started inside a cap has a slice elsewhere,
    /// and its caps ask like any other. `say` as for [`Host::admit`].
    pub fn join(
        &self,
        share: Option<&str>,
        slice: Option<&str>,
        say: impl FnMut(String),
    ) -> io::Result<Nested> {
        let Some(share) = share else {
            return Ok(Nested::Outside);
        };
        let (name, sliced) = match share.strip_suffix(SLICED) {
            Some(name) => (name, true),
            None => (share, false),
        };
        let Some(outer) = Entry::parse(name).filter(|e| e.running) else {
            return Ok(Nested::Outside);
        };
        if !sliced {
            return Ok(if self.entries()?.contains(&outer) {
                Nested::Loose
            } else {
                Nested::Outside
            });
        }
        let level = cap_level(&outer.id());
        let within = slice
            .and_then(|s| s.strip_suffix(".slice"))
            .is_some_and(|s| s.split('-').any(|l| l == level));
        if !within {
            return Ok(Nested::Outside);
        }
        // Under the gate no cap is admitted between the two steps, so the share is never
        // seen free if the outer cap ends there.
        let mut waiting = Waiting::new((self.now)(), say);
        let _gate = loop {
            if let Some(gate) = self.gate()? {
                break gate;
            }
            let now = (self.now)();
            if waiting.due(now, true) {
                waiting.say(now, BUSY);
            }
            (self.pause)(crate::POLL);
        };
        waiting.over((self.now)());
        if !self.entries()?.contains(&outer) {
            return Ok(Nested::Outside);
        }
        let name = format!("{INSIDE}{name}/{}/{}", std::process::id(), next());
        Ok(Nested::Inside(Inside {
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
    pub fn admit(&self, bytes: u64, say: impl FnMut(String)) -> io::Result<Share> {
        self.ask(bytes, true, say)
    }

    /// [`Host::admit`] for a [`Nested::Loose`] cap: an error if the host cannot hold it
    /// now, as the outer cap may be waiting for it. It waits only for the check itself.
    pub fn admit_now(&self, bytes: u64, say: impl FnMut(String)) -> io::Result<Share> {
        self.ask(bytes, false, say)
    }

    fn ask(&self, bytes: u64, patient: bool, say: impl FnMut(String)) -> io::Result<Share> {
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
        let mut waiting = Waiting::new(start, say);
        loop {
            let why = match self.check(entry, patient)? {
                Ok(share) => {
                    waiting.over((self.now)());
                    return Ok(share);
                }
                Err(why) => why,
            };
            let busy = matches!(why, Wait::Busy);
            if !patient && !busy {
                return Err(io::Error::other(format!(
                    "{}; inside a cap without a slice it cannot wait, as that one may wait for it",
                    self.explain(&entry, &why, (self.now)())?
                )));
            }
            if patient && queued.is_none() {
                queued = Some((self.bind)(&entry.name())?);
            }
            let now = (self.now)();
            if waiting.due(now, busy) {
                waiting.say(now, &self.explain(&entry, &why, now)?);
            }
            (self.pause)(if busy { crate::POLL } else { RECHECK });
        }
    }

    /// One check, and the share if the cap may run. A `patient` one lets those that waited
    /// long go first.
    fn check(&self, me: Entry, patient: bool) -> io::Result<Result<Share, Wait>> {
        // No need of the gate when the memory available cannot hold the cap whatever the
        // running ones may still take.
        if me.bytes > (self.memory)()?.available.saturating_sub(self.reserve) {
            return Ok(Err(Wait::Memory(self.see(&self.entries()?)?)));
        }
        let Some(_gate) = self.gate()? else {
            return Ok(Err(Wait::Busy));
        };
        let entries = self.entries()?;
        let seen = self.see(&entries)?;
        if me.bytes > self.room(&seen) {
            return Ok(Err(Wait::Memory(seen)));
        }
        // Small caps would keep a large one out for ever. One that would not fit even
        // with every running cap gone is held up by something else: it blocks nobody.
        let now = (self.now)();
        if let Some(first) = entries
            .iter()
            .filter(|w| patient && !w.running && w.before(&me) && w.age(now) >= PATIENCE)
            .filter(|w| w.bytes <= seen.idle.saturating_sub(self.reserve))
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

    /// The host's memory beside the running ones of these caps.
    fn see(&self, entries: &[Entry]) -> io::Result<Seen> {
        let running: Vec<_> = entries.iter().copied().filter(|e| e.running).collect();
        let held = (self.held)(&running);
        let before = held();
        let memory = (self.memory)()?;
        Ok(Seen::new(&running, &before, memory, &held()))
    }

    /// The largest cap that fits.
    fn room(&self, seen: &Seen) -> u64 {
        seen.available
            .saturating_sub(self.reserve)
            .saturating_sub(seen.growth())
    }

    fn explain(&self, me: &Entry, why: &Wait, now: u64) -> io::Result<String> {
        let head = format!("this cap needs {}", format_size(me.bytes));
        Ok(match why {
            Wait::Busy => format!("{head}; {BUSY}"),
            Wait::Behind(w) => format!(
                "{head}; the {} cap of pid {} has waited {} and goes first",
                format_size(w.bytes),
                w.pid,
                format_duration(Duration::from_secs(w.age(now).as_secs()))
            ),
            Wait::Memory(seen) => {
                let mut largest = self.entries()?;
                largest.retain(|e| e.running);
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
                    format_size(self.room(seen)),
                    format_size(seen.available),
                    format_size(self.reserve),
                    format_size(seen.growth()),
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
const BUSY: &str = "another cap is being checked";

/// Tells the caps of one process apart.
fn next() -> u32 {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Reads `memory.current` of the slice of each cap: a counter the kernel keeps live, unlike
/// `memory.stat`, and one that counts a page once however many processes share it. 0 where
/// there is no slice: such a cap is charged in full.
fn held(running: &[Entry]) -> Read {
    let ids: Vec<String> = running.iter().map(Entry::id).collect();
    let slices = crate::cap_slices(&ids);
    let current = |dir: &PathBuf| {
        let text = std::fs::read_to_string(dir.join("memory.current")).ok()?;
        text.trim().parse().ok()
    };
    Box::new(move || {
        slices
            .iter()
            .map(|dir| dir.as_ref().and_then(current).unwrap_or(0))
            .collect()
    })
}

/// What the slice of this [`crate::SHARE_ENV`] holds, for a process test.
#[cfg(feature = "integration-tests")]
#[doc(hidden)]
pub fn credit(share: &str) -> Option<u64> {
    let entry = Entry::parse(share.strip_suffix(SLICED)?)?;
    Some(held(&[entry])()[0])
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

/// The largest size a cap can ask for within `bytes`, as it can be asked for:
/// [`format_size`] rounds up.
fn largest(bytes: u64) -> String {
    match (bytes >> 30, bytes >> 20) {
        (0, 0) => "none".into(),
        (0, mib) => format!("{mib}M"),
        (gib, _) => format!("{gib}G"),
    }
}

fn meminfo() -> io::Result<String> {
    std::fs::read_to_string("/proc/meminfo")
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
        /// How much of that is cache.
        cache: Rc<Cell<u64>>,
        /// What each running cap holds.
        held: Rc<Cell<u64>>,
        now: Rc<Cell<u64>>,
    }

    impl Lab {
        fn new(available: u64) -> Lab {
            Lab {
                names: Rc::default(),
                available: Rc::new(Cell::new(available * G)),
                cache: Rc::default(),
                held: Rc::default(),
                now: Rc::new(Cell::new(1_000_000)),
            }
        }

        /// A caller; `pause` runs in place of each pause, with its number from 1.
        fn host(&self, pause: impl Fn(u32) + 'static) -> Host {
            let (available, held, now) =
                (self.available.clone(), self.held.clone(), self.now.clone());
            let (cache, clock) = (self.cache.clone(), self.now.clone());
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
                memory: Box::new(move || {
                    Ok(Memory {
                        free: available.get() - cache.get(),
                        available: available.get(),
                    })
                }),
                held: Box::new(move |running| {
                    let (held, caps) = (held.clone(), running.len());
                    Box::new(move || vec![held.get(); caps])
                }),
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

    fn running(gib: u64) -> Entry {
        Entry {
            running: true,
            bytes: gib * G,
            pid: 1,
            n: 0,
            since: 0,
        }
    }

    /// The most a new cap can ask for now.
    fn room(host: &Host) -> u64 {
        host.room(&host.see(&host.entries().unwrap()).unwrap()) / G
    }

    impl Nested {
        fn inside(self) -> Option<Inside> {
            match self {
                Nested::Inside(inside) => Some(inside),
                _ => None,
            }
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
        assert_eq!(room(&lab.never()), 30);
        let _second = lab.never().admit(30 * G, silent).unwrap();
    }

    #[test]
    fn memory_a_running_cap_just_freed_is_not_counted_twice() {
        let lab = Lab::new(60);
        let _first = lab.never().hold(running(40)).unwrap();
        lab.held.set(30 * G);
        assert_eq!(room(&lab.never()), 30);
        // It frees 10 and something else takes them: the same is available, and the cap may
        // take 10 more.
        lab.held.set(20 * G);
        assert_eq!(room(&lab.never()), 20);
        let e = lab.never().admit_now(30 * G, silent).unwrap_err();
        assert!(e.to_string().contains("room for 20G"), "{e}");
    }

    #[test]
    fn memory_that_changes_hands_during_a_check_gives_no_credit() {
        // The cap frees 10 or takes them back while the host's memory is read.
        for reads in [[30, 20], [20, 30]] {
            let lab = Lab::new(60);
            let _first = lab.never().hold(running(40)).unwrap();
            let mut host = lab.never();
            host.held = Box::new(move |_| {
                let left = RefCell::new(reads.to_vec());
                Box::new(move || vec![left.borrow_mut().remove(0) * G])
            });
            assert_eq!(room(&host), 20, "{reads:?}");
        }
    }

    #[test]
    fn cache_that_may_be_a_caps_own_gives_no_credit() {
        let lab = Lab::new(60);
        let _first = lab.never().hold(running(30)).unwrap();
        lab.held.set(25 * G);
        assert_eq!(room(&lab.never()), 35);
        // Up to 15 of the 25 may be cache, which counts as available already.
        lab.cache.set(15 * G);
        assert_eq!(room(&lab.never()), 20);
        // All of it may: the cap is charged in full.
        lab.cache.set(50 * G);
        assert_eq!(room(&lab.never()), 10);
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
            |share: &str, slice: Option<&str>| host.join(Some(share), slice, silent).unwrap();
        let inside = |share: &str, slice: Option<&str>| inside(share, slice).inside().is_some();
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
        assert!(!inside("nonsense", None));
        let join = |share: Option<&str>| host.join(share, Some(&own), silent).unwrap();
        assert!(matches!(join(None), Nested::Outside));
        assert!(matches!(join(Some(&share)), Nested::Loose));
        drop(outer);
        assert!(matches!(join(Some(&sliced)), Nested::Outside));
        assert!(matches!(join(Some(&share)), Nested::Outside));
    }

    #[test]
    fn caps_inside_one_without_a_slice_take_shares_of_their_own_or_are_refused() {
        let lab = Lab::new(110);
        let host = lab.never();
        let outer = host.admit(32 * G, silent).unwrap();
        let first = host.admit_now(32 * G, silent).unwrap();
        let refused = host.admit_now(32 * G, silent).unwrap_err().to_string();
        assert!(
            refused.starts_with("this cap needs 32G and the host has room for 26G"),
            "{refused}"
        );
        // Not even by a waiting cap that would go first.
        let _waiter = lab.waiter(80, PATIENCE);
        let second = host.admit_now(26 * G, silent).unwrap();
        // The two that outlive the outer cap are charged for what each may take.
        drop(outer);
        assert_eq!(room(&host), 32);
        drop((first, second));
        assert_eq!(room(&host), 90);
    }

    #[test]
    fn a_share_lasts_until_the_last_cap_inside_ends() {
        let lab = Lab::new(90);
        let host = lab.never();
        let outer = host.admit(60 * G, silent).unwrap();
        let (share, slice) = names(&outer);
        let join = || {
            let nested = host.join(Some(&share), Some(&slice), silent).unwrap();
            nested.inside().expect("still held")
        };
        let (first, second) = (join(), join());
        // One share, however many hold it.
        assert_eq!(host.entries().unwrap(), [outer.entry]);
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
        let nested = host.join(Some(&share), Some(&slice), silent).unwrap();
        assert!(matches!(nested, Nested::Outside));
    }

    /// The [`crate::SHARE_ENV`] and [`crate::SLICE_ENV`] inside a cap with a slice.
    fn names(outer: &Share) -> (String, String) {
        let Admitted { share, id } = outer.admitted();
        (
            format!("{share}{SLICED}"),
            format!("app-{}.slice", cap_level(&id)),
        )
    }

    #[test]
    fn a_reused_pid_does_not_find_an_earlier_slice() {
        let old = Entry::parse("run/1/7/0/100").unwrap();
        let new = Entry::parse("run/1/7/0/200").unwrap();
        assert_ne!(cap_level(&old.id()), cap_level(&new.id()));
    }

    #[test]
    fn a_cap_inside_says_that_it_waits_for_a_check() {
        let polls = |time: Duration| (time.as_millis() / crate::POLL.as_millis()) as u32;
        let run = |checked_for: Duration, now: bool| {
            let lab = Lab::new(90);
            let outer = lab.never().admit(60 * G, silent).unwrap();
            let (share, slice) = names(&outer);
            let gate = RefCell::new(lab.never().gate().unwrap());
            let host = lab.host(move |n| {
                assert!(n <= polls(checked_for));
                if n == polls(checked_for) {
                    gate.borrow_mut().take();
                }
            });
            let mut said = Vec::new();
            let say = |line| said.push(line);
            if now {
                host.admit_now(G, say).unwrap();
            } else {
                let nested = host.join(Some(&share), Some(&slice), say).unwrap();
                assert!(nested.inside().is_some());
            }
            said
        };
        for now in [false, true] {
            assert!(run(Duration::from_secs(59), now).is_empty());
            let said = run(Duration::from_secs(130), now);
            assert_eq!(said.len(), 3, "{said:?}");
            for (line, waited) in said.iter().zip(["1m", "2m"]) {
                assert!(
                    line.starts_with(&format!("waiting for memory for {waited}: ")),
                    "{said:?}"
                );
                assert!(line.ends_with(BUSY), "{said:?}");
            }
            assert_eq!(
                said[2],
                "the host has room; waited 130s, which --time does not count"
            );
        }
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
            match lab.never().check(small, true).unwrap() {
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
        host.memory = Box::new(|| Err(io::Error::other("no figure")));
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
