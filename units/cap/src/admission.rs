//! Host-wide admission of `hgl-ai cap` (hgl-ai#3051, docs/roles.md ROLE-17).
//!
//! A cap limits one command; nothing limited their sum. Before its command starts, a cap
//! takes a [`Share`] of the host: the sizes of all running caps and its own must stay
//! within [`Settings::total`], and `MemAvailable` must be at least [`Settings::reserve`]
//! and [`Settings::start_percent`] of its size. Else it waits, the oldest first. What other
//! caps hold is never read: it can change between any two readings.
//!
//! A share is an abstract Unix socket whose name says who holds how much. Every user of
//! the host sees it in `/proc/net/unix`, it needs no directory or permission, and the
//! kernel drops it with its process. Checks are made one at a time, under a socket too.
//!
//! A cap inside an admitted one takes no share and never waits, which could be for the
//! outer one: the outer cap's slice holds them all to its size ([`crate::run_admitted`]).
//! It holds a name for the outer cap's share, which so lasts until the last of them ends.
//! Where the outer cap has no slice, nothing holds them together once it ends: a cap
//! inside takes a share of its own at once, or is refused.
//!
//! A cap in another cap's sandbox can take no name ([`confined`]) and no way out of the
//! outer one, which stops all that is in it before it ends. So it takes no share and holds
//! none ([`in_sandbox`]). Where it is in no slice of a cap with a share it is refused, as
//! it would need one.
//!
//! It fails closed: a figure that cannot be read is an error, never a free host. A signal
//! to this process ends a wait ([`crate::catch_signals`]).
//!
//! The operator's text is `ADMISSION.md`. From v2's `crates/cap/src/admission.rs`. The
//! names are the same, so v2's caps and these share one host.

use std::any::Any;
use std::cell::Cell;
use std::io;
use std::os::linux::net::SocketAddrExt as _;
use std::os::unix::net::{SocketAddr, UnixDatagram};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

mod settings;
pub use settings::host_settings;
pub(crate) use settings::inspect_settings;

use crate::{Admitted, SLICED, cap_level, format_duration, format_size};

/// The host's settings for caps: `[cap]` of its configuration, by the same names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settings {
    /// Bytes all running caps may hold together (`total_gib`),
    pub total: u64,
    /// each counted at this part of its size (`count_percent`): few come near their limit.
    pub count_percent: u32,
    /// Bytes that stay available when a cap starts (`reserve_gib`), beside
    pub reserve: u64,
    /// this part of its size.
    pub start_percent: u32,
    /// How long a waiting cap keeps later ones from starting; zero: not at all.
    pub block_for: Duration,
    /// Time between two checks of a waiting cap, at most: it also checks before each line.
    pub recheck: Duration,
    /// How often a waiting cap says what it waits for.
    pub report_every: Duration,
    /// How long the last processes of an ended cap may take to exit before its slice is
    /// left to them.
    pub slice_wait: Duration,
}

impl Settings {
    /// What caps of `bytes` together count against [`Settings::total`].
    pub(crate) fn counted(&self, bytes: u64) -> u64 {
        let part = (u128::from(bytes) * u128::from(self.count_percent)).div_ceil(100);
        u64::try_from(part).unwrap_or(u64::MAX)
    }

    /// The names of the settings behind a sum, for a message.
    fn sum_of(&self) -> String {
        match self.count_percent {
            100 => "cap.total_gib".into(),
            part => format!("cap.total_gib, each counted at {part}% cap.count_percent"),
        }
    }

    /// What must be available for a cap of this size to start.
    pub(crate) fn needs(&self, bytes: u64) -> u64 {
        let start = (u128::from(bytes) * u128::from(self.start_percent)).div_ceil(100);
        self.reserve
            .saturating_add(u64::try_from(start).unwrap_or(u64::MAX))
    }

    /// How [`Settings::needs`] comes about, for a message.
    fn needed(&self, bytes: u64) -> String {
        format!(
            "{} available ({} cap.reserve_gib and {}% cap.start_percent)",
            tenths(self.needs(bytes), true),
            format_size(self.reserve),
            self.start_percent
        )
    }
}

/// `bytes` with at most one decimal, rounded up or down. With what is needed rounded up
/// and what there is rounded down, a message never shows a shortfall as two equal sizes.
fn tenths(bytes: u64, up: bool) -> String {
    let units = [(50, "P"), (40, "T"), (30, "G"), (20, "M"), (10, "K")];
    let Some((shift, unit)) = units.into_iter().find(|(shift, _)| bytes >> shift != 0) else {
        return bytes.to_string();
    };
    let (ten, one) = (u128::from(bytes) * 10, 1u128 << shift);
    let n = if up { ten.div_ceil(one) } else { ten / one };
    match n % 10 {
        0 => format!("{}{unit}", n / 10),
        tenth => format!("{}.{tenth}{unit}", n / 10),
    }
}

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
    slice_wait: Duration,
    _name: Name,
}

impl Share {
    /// What [`crate::run_admitted`] needs of it.
    pub fn admitted(&self) -> Admitted {
        Admitted {
            share: self.entry.name(),
            id: self.entry.id(),
            slice_wait: self.slice_wait,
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

/// Non-destructive preview of nesting in an outer cap (`SHARE_ENV` / `SLICE_ENV`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PreviewNested {
    Outside,
    Inside,
    Loose,
}

/// Inspect whether this process is nested in a live outer cap without acquiring `gate`
/// or binding any abstract socket.
pub(crate) fn preview_nested(
    share: Option<&str>,
    slice: Option<&str>,
) -> io::Result<PreviewNested> {
    let Some(share) = share else {
        return Ok(PreviewNested::Outside);
    };
    let (name, sliced) = match share.strip_suffix(SLICED) {
        Some(name) => (name, true),
        None => (share, false),
    };
    let Some(outer) = Entry::parse(name).filter(|e| e.running) else {
        return Ok(PreviewNested::Outside);
    };
    if !sliced {
        let table = std::fs::read("/proc/net/unix")?;
        return Ok(
            if entries(parse_sockets(&table, PREFIX))?.contains(&outer) {
                PreviewNested::Loose
            } else {
                PreviewNested::Outside
            },
        );
    }
    let level = cap_level(&outer.id());
    let within = slice
        .and_then(|s| s.strip_suffix(".slice"))
        .is_some_and(|s| s.split('-').any(|l| l == level));
    if !within {
        return Ok(PreviewNested::Outside);
    }
    let table = std::fs::read("/proc/net/unix")?;
    Ok(
        if entries(parse_sockets(&table, PREFIX))?.contains(&outer) {
            PreviewNested::Inside
        } else {
            PreviewNested::Outside
        },
    )
}

/// Read `MemTotal` from `/proc/meminfo` without modifying any state.
pub(crate) fn host_ram() -> io::Result<u64> {
    meminfo("MemTotal:")
}

/// Why a cap waits.
#[derive(Debug)]
enum Wait {
    /// Another cap is being checked.
    Busy,
    /// The running caps, these, leave too little of [`Settings::total`].
    Sum(Vec<Entry>),
    /// Too little memory is available: this much.
    Memory(u64),
    /// The oldest waiting cap and the number that go before this one.
    Behind { first: Entry, ahead: u32 },
}

impl Wait {
    /// The next cap in line checks soon enough to follow a short command.
    /// Those further back check less often.
    fn pause(&self, recheck: Duration) -> Duration {
        match self {
            Self::Busy => crate::POLL,
            Self::Sum(_) | Self::Memory(_) => recheck,
            Self::Behind { ahead, .. } => crate::POLL.saturating_mul(*ahead).min(recheck),
        }
    }
}

fn sum(running: &[Entry]) -> u64 {
    let sizes = running.iter().map(|e| e.bytes);
    sizes.fold(0, u64::saturating_add)
}

/// Says that a cap waits, again after each [`Settings::report_every`], and when it ends.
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
    fn due(&self, now: u64, busy: bool, every: Duration) -> bool {
        (self.said.is_none() && !busy) || self.left(now, every).is_zero()
    }

    /// Time until the next line, counted from the last one or else from the start.
    fn left(&self, now: u64, every: Duration) -> Duration {
        let since = now.saturating_sub(self.said.unwrap_or(self.start));
        Duration::from_millis((every.as_millis() as u64).saturating_sub(since))
    }

    fn say(&mut self, now: u64, why: &str, settings: &Settings) {
        self.said = Some(now);
        let waited = self.waited(now);
        (self.say)(format!(
            "waiting for memory for {waited}: {why} [cap: recheck {}, report_every {}, block_for {}]",
            format_duration(settings.recheck),
            format_duration(settings.report_every),
            format_duration(settings.block_for),
        ));
    }

    fn over(&mut self, now: u64, how: &str) {
        if self.said.is_some() {
            let waited = self.waited(now);
            (self.say)(format!(
                "{how}; waited {waited}, which --time does not count"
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
/// The host's settings now; `None` if they cannot be read.
type Read = dyn Fn() -> Option<Settings>;

/// The host's memory, and the caps that share it.
pub struct Host {
    /// `MemTotal`, in bytes.
    ram: u64,
    read: Box<Read>,
    /// The settings in force: the last good ones read.
    settings: Cell<Settings>,
    /// `MemAvailable`, in bytes.
    available: Box<dyn Fn() -> io::Result<u64>>,
    bind: Box<Bind>,
    names: Box<Names>,
    /// Milliseconds since boot, the same for every process.
    now: Box<dyn Fn() -> u64>,
    pause: Box<dyn Fn(Duration)>,
    /// Whether a signal asked this process to stop.
    stopped: Box<dyn Fn() -> bool>,
}

impl Host {
    /// This host. A waiting cap calls `read` again before each check, so a change needs no
    /// restart; while it gives `None` the last settings hold, at first `default`.
    pub fn native(
        default: Settings,
        read: impl Fn() -> Option<Settings> + 'static,
    ) -> io::Result<Host> {
        let (bind, names) = sockets(PREFIX);
        Ok(Host {
            bind,
            names,
            ram: meminfo("MemTotal:")?,
            settings: Cell::new(read().unwrap_or(default)),
            read: Box::new(read),
            available: Box::new(|| meminfo("MemAvailable:")),
            now: Box::new(since_boot),
            pause: Box::new(pause),
            stopped: Box::new(crate::signalled),
        })
    }

    /// A host with memory enough and caps of its own, for a process test. It checks again
    /// without a pause.
    #[cfg(any(test, feature = "integration"))]
    #[doc(hidden)]
    pub fn scripted(space: &str, settings: Settings) -> Host {
        let (bind, names) = sockets(&format!("{space}/"));
        Host {
            bind,
            names,
            ram: u64::MAX,
            settings: Cell::new(settings),
            read: Box::new(|| None),
            available: Box::new(|| Ok(u64::MAX)),
            now: Box::new(since_boot),
            pause: Box::new(|_| ()),
            stopped: Box::new(|| false),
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
        let mut waiting = Waiting::new((self.now)(), say);
        let gate = loop {
            if let Some(gate) = self.gate()? {
                break gate;
            }
            let (now, settings) = ((self.now)(), self.settings.get());
            if waiting.due(now, true, settings.report_every) {
                waiting.say(now, BUSY, &settings);
            }
            self.rest(crate::POLL)?;
        };
        // Under the gate no cap is admitted between the two steps, so the share is never
        // seen free if the outer cap ends there.
        let nested = if self.entries()?.contains(&outer) {
            let name = format!("{INSIDE}{name}/{}/{}", std::process::id(), next());
            Nested::Inside(Inside {
                _name: (self.bind)(&name)?,
            })
        } else {
            Nested::Outside
        };
        // Whoever reads these lines may be slow, and must not hold up the other caps.
        drop(gate);
        let how = match nested {
            Nested::Inside(_) => "joined the cap this one is in",
            _ => "the cap this one was in has ended",
        };
        self.go_on()?;
        waiting.over((self.now)(), how);
        Ok(nested)
    }

    /// An error if a signal asked this process to stop. Asked after each pause and again
    /// before a cap is let through, as a signal can come during the check too. A later one
    /// goes to the command ([`crate::catch_signals`]).
    fn go_on(&self) -> io::Result<()> {
        if (self.stopped)() {
            return Err(io::Error::other("stopped while it waited for the host"));
        }
        Ok(())
    }

    /// Pause before the next check, then read the settings for it. Never under the gate:
    /// the file may be slow to read. An error if a signal asked this process to stop.
    fn rest(&self, pause: Duration) -> io::Result<()> {
        (self.pause)(pause);
        self.go_on()?;
        if let Some(settings) = (self.read)() {
            self.settings.set(settings);
        }
        Ok(())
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
    /// wait starts, after each [`Settings::report_every`] and when it ends.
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
        let mut queued = None;
        let mut waiting = Waiting::new(start, say);
        loop {
            let settings = self.settings.get();
            let never = if settings.counted(bytes) > settings.total {
                let total = format_size(settings.total);
                let by = settings.sum_of();
                Some(format!("all caps together have {total} ({by})"))
            } else if settings.needs(bytes) > self.ram {
                let (needed, ram) = (settings.needed(bytes), tenths(self.ram, false));
                Some(format!("it needs {needed} and the host has {ram}"))
            } else {
                None
            };
            if let Some(why) = never {
                let size = format_size(bytes);
                return Err(io::Error::other(format!(
                    "a cap of {size} never fits this host: {why}"
                )));
            }
            let why = match self.check(entry)? {
                Ok(share) => {
                    // Whoever reads the last line may be slow, and must not keep this cap
                    // in the queue, where it holds up later ones.
                    drop(queued.take());
                    self.go_on()?;
                    waiting.over((self.now)(), "the host has room");
                    return Ok(share);
                }
                Err(why) => why,
            };
            let now = (self.now)();
            let busy = matches!(why, Wait::Busy);
            if !patient && !busy {
                return Err(io::Error::other(format!(
                    "{}; inside a cap without a slice it cannot wait, as that one may wait for it",
                    self.explain(&entry, &why, now)
                )));
            }
            if patient && queued.is_none() {
                queued = Some((self.bind)(&entry.name())?);
            }
            if waiting.due(now, busy, settings.report_every) {
                waiting.say(now, &self.explain(&entry, &why, now), &settings);
            }
            let mut pause = why.pause(settings.recheck);
            if !busy {
                // A line that is due before the next check brings the check forward, so
                // that it says what holds then. The clock is read again, as whoever reads
                // the last line may have been slow.
                let left = waiting.left((self.now)(), settings.report_every);
                pause = pause.min(left.max(crate::POLL));
            }
            self.rest(pause)?;
        }
    }

    /// One check, and the share if the cap may run.
    fn check(&self, me: Entry) -> io::Result<Result<Share, Wait>> {
        let Some(_gate) = self.gate()? else {
            return Ok(Err(Wait::Busy));
        };
        let settings = self.settings.get();
        let now = (self.now)();
        let (running, waiting): (Vec<_>, Vec<_>) =
            self.entries()?.into_iter().partition(|e| e.running);
        if settings.counted(sum(&running).saturating_add(me.bytes)) > settings.total {
            return Ok(Err(Wait::Sum(running)));
        }
        let available = (self.available)()?;
        if available < settings.needs(me.bytes) {
            return Ok(Err(Wait::Memory(available)));
        }
        let blockers = waiting
            .into_iter()
            .filter(|w| w.before(&me) && w.age(now) < settings.block_for);
        if let Some(first) = blockers.clone().min_by_key(|w| (w.since, w.pid, w.n)) {
            let ahead = u32::try_from(blockers.count()).unwrap_or(u32::MAX);
            return Ok(Err(Wait::Behind { first, ahead }));
        }
        self.hold(Entry {
            running: true,
            ..me
        })
        .map(Ok)
    }

    /// Why, by what the check itself read.
    fn explain(&self, me: &Entry, why: &Wait, now: u64) -> String {
        let settings = self.settings.get();
        let size = format_size(me.bytes);
        match why {
            Wait::Busy => format!("this cap needs {size}; {BUSY}"),
            Wait::Behind { first: w, .. } => format!(
                "this cap needs {size}; the {} cap of pid {} has waited {} and goes first until {} (cap.block_for)",
                format_size(w.bytes),
                w.pid,
                format_duration(Duration::from_secs(w.age(now).as_secs())),
                format_duration(settings.block_for),
            ),
            Wait::Sum(running) => {
                let mut largest = running.clone();
                largest.sort_by_key(|e| std::cmp::Reverse(e.bytes));
                let names: Vec<_> = largest
                    .iter()
                    .map(|e| format!("{} pid {}", format_size(e.bytes), e.pid))
                    .collect();
                format!(
                    "this cap needs {size} and {} running cap(s) have {} of {} ({}): {}",
                    running.len(),
                    tenths(settings.counted(sum(running)), true),
                    format_size(settings.total),
                    settings.sum_of(),
                    names.join(", "),
                )
            }
            Wait::Memory(available) => format!(
                "a cap of {} needs {} and the host has {}",
                tenths(me.bytes, true),
                settings.needed(me.bytes),
                tenths(*available, false),
            ),
        }
    }

    fn hold(&self, entry: Entry) -> io::Result<Share> {
        Ok(Share {
            _name: (self.bind)(&entry.name())?,
            slice_wait: self.settings.get().slice_wait,
            entry,
        })
    }

    /// Every live cap of the host, waiting or running. A running one is live as long as
    /// a cap inside it is, and counts once.
    fn entries(&self) -> io::Result<Vec<Entry>> {
        entries((self.names)()?)
    }
}

/// The caps that `names` tell of, each once.
fn entries(names: Vec<String>) -> io::Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for name in names {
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

/// Whether this process is in a cap's sandbox, whose filter refuses it every name.
pub fn confined() -> bool {
    let filtered = std::fs::read_to_string("/proc/self/status")
        .is_ok_and(|text| text.lines().any(|l| l == "Seccomp:\t2"));
    let name = format!("hgl-ai-cap-probe/{}/{}", std::process::id(), next());
    filtered
        && SocketAddr::from_abstract_name(name)
            .and_then(|address| UnixDatagram::bind_addr(&address))
            .is_err_and(|e| e.kind() == io::ErrorKind::PermissionDenied)
}

/// Whether a [`confined`] cap may run: only in the slice of a cap that has a share of the
/// host. Its cgroup tells, as nothing in a sandbox can leave that one, whatever became of
/// the environment. A memory limit alone does not count: nobody has counted it for the host.
pub fn in_sandbox() -> io::Result<()> {
    let group = crate::cgroup_of("self").unwrap_or_default();
    let table = std::fs::read("/proc/net/unix")?;
    if held(&group, &entries(parse_sockets(&table, PREFIX))?) {
        return Ok(());
    }
    Err(io::Error::other(
        "in this sandbox a cap can take no share of the host, and it has no slice of a cap with one around it",
    ))
}

/// Whether the cgroup path `group` is in the slice of one of the `running` caps.
fn held(group: &str, running: &[Entry]) -> bool {
    let slices = group
        .split('/')
        .filter_map(|dir| dir.strip_suffix(".slice"));
    let levels: Vec<&str> = slices.flat_map(|slice| slice.split('-')).collect();
    running
        .iter()
        .any(|e| e.running && levels.contains(&cap_level(&e.id()).as_str()))
}

/// Starts the names of this host's caps, v2's too.
const PREFIX: &str = "hgl-ai-cap/";

/// Starts the name a cap inside another holds.
const INSIDE: &str = "in/";
const BUSY: &str = "another cap is being checked";

/// Tells the caps of one process apart.
fn next() -> u32 {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// For the slice of a cap without a share: an id as [`Entry::id`] makes it, and
/// [`Settings::slice_wait`].
pub(crate) fn unshared() -> (String, Duration) {
    let file = hgl_ai_kit::settings::default_path().ok();
    let (default, read) = host_settings(file);
    let id = format!("{}_{}_{}", std::process::id(), next(), since_boot());
    (id, read().unwrap_or(default).slice_wait)
}

/// The names that start with `prefix`, as abstract sockets.
fn sockets(prefix: &str) -> (Box<Bind>, Box<Names>) {
    let (prefix, ours) = (prefix.to_owned(), prefix.to_owned());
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

fn meminfo(key: &str) -> io::Result<u64> {
    parse_meminfo(&std::fs::read_to_string("/proc/meminfo")?, key)
}

fn parse_meminfo(text: &str, key: &str) -> io::Result<u64> {
    text.lines()
        .find_map(|l| l.strip_prefix(key)?.trim().strip_suffix(" kB"))
        .and_then(|kb| kb.trim().parse::<u64>().ok()?.checked_mul(1024))
        .ok_or_else(|| io::Error::other(format!("/proc/meminfo has no usable {key}")))
}

/// Sleep for `time`, or until a signal asks this process to stop.
fn pause(time: Duration) {
    let start = Instant::now();
    while !crate::signalled() {
        let left = time.saturating_sub(start.elapsed());
        if left.is_zero() {
            break;
        }
        std::thread::sleep(left.min(crate::POLL));
    }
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
    use std::cell::RefCell;
    use std::collections::HashSet;
    use std::rc::Rc;

    const G: u64 = 1 << 30;
    const SETTINGS: Settings = Settings {
        total: 70 * G,
        reserve: 20 * G,
        count_percent: 100,
        start_percent: 25,
        block_for: Duration::from_secs(300),
        recheck: Duration::from_secs(2),
        report_every: Duration::from_secs(60),
        slice_wait: Duration::from_secs(1),
    };

    /// Hosts of one test share its memory, clock and names.
    struct Lab {
        names: Rc<RefCell<HashSet<String>>>,
        available: Rc<Cell<u64>>,
        settings: Rc<Cell<Option<Settings>>>,
        now: Rc<Cell<u64>>,
    }

    impl Lab {
        fn new() -> Lab {
            Lab {
                names: Rc::default(),
                available: Rc::new(Cell::new(90 * G)),
                settings: Rc::default(),
                now: Rc::new(Cell::new(1_000_000)),
            }
        }

        /// A caller; `pause` runs in place of each pause, with its number from 1.
        fn host(&self, pause: impl Fn(u32) + 'static) -> Host {
            let (available, now) = (self.available.clone(), self.now.clone());
            let (settings, clock) = (self.settings.clone(), self.now.clone());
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
                ram: 100 * G,
                settings: Cell::new(SETTINGS),
                read: Box::new(move || settings.get()),
                available: Box::new(move || Ok(available.get())),
                now: Box::new(move || now.get()),
                pause: Box::new(move |d| {
                    clock.set(clock.get() + d.as_millis() as u64);
                    pauses.set(pauses.get() + 1);
                    pause(pauses.get());
                }),
                stopped: Box::new(|| false),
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
        let lab = Lab::new();
        // 70 for all caps: 40 and 40 do not fit together.
        let first = lab.never().admit(40 * G, silent).unwrap();
        let first = RefCell::new(Some(first));
        let limits = "[cap: recheck 2s, report_every 1m, block_for 5m]";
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
                    "waiting for memory for 0s: this cap needs 40G and 1 running cap(s) have 40G of 70G (cap.total_gib): 40G pid {me} {limits}"
                ),
                format!(
                    "waiting for memory for 1m: this cap needs 40G and 1 running cap(s) have 40G of 70G (cap.total_gib): 40G pid {me} {limits}"
                ),
                "the host has room; waited 80s, which --time does not count".into(),
            ]
        );
    }

    #[test]
    fn caps_that_fit_together_run_together() {
        let lab = Lab::new();
        let _first = lab.never().admit(40 * G, silent).unwrap();
        let _second = lab.never().admit(30 * G, silent).unwrap();
        assert_eq!(lab.never().entries().unwrap().len(), 2);
    }

    #[test]
    fn caps_count_at_their_share_of_the_total() {
        let lab = Lab::new();
        let half = Settings {
            count_percent: 50,
            ..SETTINGS
        };
        let host = || {
            let host = lab.never();
            host.settings.set(half);
            host
        };
        // 60 + 50 + 30 of 70, each at half: exactly full. The size itself stays the limit.
        let first = host().admit(60 * G, silent).unwrap();
        assert_eq!(first.entry.bytes, 60 * G);
        let _second = host().admit(50 * G, silent).unwrap();
        let _third = host().admit(30 * G, silent).unwrap();
        let said = host().admit_now(2 * G, silent).unwrap_err().to_string();
        assert!(
            said.contains("have 70G of 70G (cap.total_gib, each counted at 50% cap.count_percent)"),
            "{said}"
        );
        // One that reads 100 counts the same caps whole.
        assert!(lab.never().admit_now(G, silent).is_err());
    }

    #[test]
    fn a_cap_starts_with_the_reserve_and_a_quarter_of_its_size_available() {
        let lab = Lab::new();
        lab.available.set(30 * G - 1);
        let available = lab.available.clone();
        let host = lab.host(move |n| {
            assert_eq!(n, 1);
            available.set(30 * G);
        });
        let mut said = Vec::new();
        let _first = host.admit(40 * G, |l| said.push(l)).unwrap();
        assert!(
            said[0].contains("a cap of 40G needs 30G available (20G cap.reserve_gib and 25% cap.start_percent) and the host has 29.9G"),
            "{said:?}"
        );
        // What the first may still take is not held back.
        let _second = lab.never().admit(30 * G, silent).unwrap();
    }

    #[test]
    fn a_shortfall_shows_in_the_message_and_a_part_of_a_byte_counts() {
        let lab = Lab::new();
        let refused = |bytes, available| {
            lab.available.set(available);
            let refused = lab.never().admit_now(bytes, silent);
            refused.unwrap_err().to_string()
        };
        let said = refused(40 * G, 59 * G / 2);
        assert!(
            said.starts_with("a cap of 40G needs 30G available ")
                && said.contains(" and the host has 29.5G;"),
            "{said}"
        );
        // A quarter of this is 10 GiB and a quarter of a byte.
        assert_eq!(SETTINGS.needs(40 * G + 1), 30 * G + 1);
        let said = refused(40 * G + 1, 30 * G);
        assert!(
            said.starts_with("a cap of 40.1G needs 30.1G available ")
                && said.contains(" and the host has 30G;"),
            "{said}"
        );
        lab.available.set(30 * G + 1);
        lab.never().admit(40 * G + 1, silent).unwrap();
        assert_eq!(tenths(1023, true), "1023");
        assert_eq!(tenths(G - 1, false), "1023.9M");
        assert_eq!(tenths(G - 1, true), "1024M");
        assert_eq!(tenths(u64::MAX, false), "16383.9P");
    }

    #[test]
    fn a_waiting_cap_reports_on_time_when_checks_are_further_apart() {
        let lab = Lab::new();
        let first = lab.never().admit(70 * G, silent).unwrap();
        let first = RefCell::new(Some(first));
        let host = lab.host(move |n| {
            assert!(n <= 3);
            if n == 3 {
                first.borrow_mut().take();
            }
        });
        host.settings.set(Settings {
            recheck: Duration::from_secs(300),
            ..SETTINGS
        });
        let mut said = Vec::new();
        host.admit(10 * G, |line| said.push(line)).unwrap();
        assert_eq!(said.len(), 4, "{said:?}");
        for (line, waited) in said.iter().zip(["0s", "1m", "2m"]) {
            assert!(
                line.starts_with(&format!("waiting for memory for {waited}: ")),
                "{said:?}"
            );
        }
        assert!(said[3].contains("; waited 3m, "), "{said:?}");
    }

    #[test]
    fn a_cap_looks_again_by_its_place_in_the_line() {
        let recheck = Duration::from_secs(2);
        let first = Entry {
            running: false,
            bytes: G,
            pid: 1,
            n: 0,
            since: 0,
        };
        let behind = |ahead| Wait::Behind { first, ahead }.pause(recheck);
        assert_eq!(behind(1), crate::POLL);
        assert_eq!(behind(10), crate::POLL * 10);
        assert_eq!(behind(1000), recheck);
        assert_eq!(behind(u32::MAX), recheck);
        assert_eq!(Wait::Memory(0).pause(recheck), recheck);
        assert_eq!(Wait::Sum(Vec::new()).pause(recheck), recheck);
    }

    #[test]
    fn a_slow_reader_does_not_put_off_the_next_report() {
        let lab = Lab::new();
        let first = lab.never().admit(70 * G, silent).unwrap();
        let first = RefCell::new(Some(first));
        let host = lab.host(move |n| {
            assert!(n <= 3);
            if n == 3 {
                first.borrow_mut().take();
            }
        });
        host.settings.set(Settings {
            recheck: Duration::from_secs(300),
            ..SETTINGS
        });
        // Seconds until each line is read: less than `report_every`, then more.
        let mut slow = [30, 90].into_iter();
        let mut said = Vec::new();
        host.admit(10 * G, |line| {
            lab.now.set(lab.now.get() + slow.next().unwrap_or(0) * 1000);
            said.push(line);
        })
        .unwrap();
        assert_eq!(said.len(), 4, "{said:?}");
        // The third is overdue when the second is read, and comes at once.
        for (line, waited) in said.iter().zip(["0s", "1m", "150s"]) {
            assert!(
                line.starts_with(&format!("waiting for memory for {waited}: ")),
                "{said:?}"
            );
        }
        assert!(said[3].contains("; waited 210s, "), "{said:?}");
    }

    #[test]
    fn an_admitted_cap_leaves_the_queue_before_it_says_so() {
        let lab = Lab::new();
        let first = lab.never().admit(70 * G, silent).unwrap();
        let first = RefCell::new(Some(first));
        let host = lab.host(move |n| {
            assert_eq!(n, 1);
            first.borrow_mut().take();
        });
        let mut later = None;
        let _second = host
            .admit(10 * G, |line| {
                if line.starts_with("the host has room") {
                    let entries = lab.never().entries().unwrap();
                    assert!(entries.iter().all(|e| e.running), "{entries:?}");
                    // The clock stands still, so the later one asks after the second.
                    lab.now.set(lab.now.get() + 1);
                    later = Some(lab.never().admit(10 * G, silent).unwrap());
                }
            })
            .unwrap();
        assert!(later.is_some());
        assert_eq!(lab.never().entries().unwrap().len(), 2);
    }

    #[test]
    fn a_waiting_cap_takes_up_changed_settings() {
        let lab = Lab::new();
        let settings = lab.settings.clone();
        let changed = Settings {
            total: 80 * G,
            recheck: Duration::from_secs(7),
            report_every: Duration::from_secs(14),
            ..SETTINGS
        };
        let first = lab.never().admit(40 * G, silent).unwrap();
        let first = RefCell::new(Some(first));
        // Unreadable, then changed, then unreadable again: the last good ones hold.
        let host = lab.host(move |n| match n {
            3 => settings.set(Some(changed)),
            4 => settings.set(None),
            8 => drop(first.borrow_mut().take()),
            _ => assert!(n < 8),
        });
        let mut said = Vec::new();
        let _second = host.admit(50 * G, |line| said.push(line)).unwrap();
        assert_eq!(said.len(), 4, "{said:?}");
        assert!(said[0].contains("of 70G (cap.total_gib)"), "{said:?}");
        assert!(said[0].contains("recheck 2s"), "{said:?}");
        for (line, waited) in said[1..3].iter().zip(["14s", "28s"]) {
            assert!(line.contains(&format!("for {waited}: ")), "{said:?}");
            assert!(line.contains("of 80G (cap.total_gib)"), "{said:?}");
            assert!(line.contains("recheck 7s, report_every 14s"), "{said:?}");
        }
    }

    #[test]
    fn settings_changed_while_another_cap_is_checked_hold_at_the_next_check() {
        for nested in [false, true] {
            let lab = Lab::new();
            let _running = lab.never().admit(30 * G, silent).unwrap();
            let outer = lab.never().admit(G, silent).unwrap();
            let (share, slice) = names(&outer);
            let held = RefCell::new(Some((outer, lab.never().gate().unwrap())));
            let settings = lab.settings.clone();
            let host = lab.host(move |n| match n {
                2 => settings.set(Some(Settings {
                    total: 60 * G,
                    ..SETTINGS
                })),
                3 => settings.set(None),
                4 => drop(held.borrow_mut().take()),
                _ => assert!(n < 4),
            });
            if nested {
                let joined = host.join(Some(&share), Some(&slice), silent).unwrap();
                assert!(matches!(joined, Nested::Outside));
            }
            // 30 and 40 fit in the old total of 70.
            let e = host.admit_now(40 * G, silent).unwrap_err().to_string();
            assert!(e.contains("have 30G of 60G"), "{e}");
        }
    }

    #[test]
    fn a_changed_total_can_refuse_a_waiting_cap() {
        let lab = Lab::new();
        let _first = lab.never().admit(40 * G, silent).unwrap();
        lab.settings.set(Some(Settings {
            total: 59 * G,
            ..SETTINGS
        }));
        let e = lab.host(|n| assert_eq!(n, 1)).admit(60 * G, |_| ());
        let e = e.unwrap_err().to_string();
        assert!(e.contains("all caps together have 59G"), "{e}");
    }

    #[test]
    fn caps_inside_a_running_one_are_held_to_it_and_need_no_share() {
        let lab = Lab::new();
        let host = lab.never();
        let outer = host.admit(60 * G, silent).unwrap();
        let Admitted { share, id, .. } = outer.admitted();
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
        let lab = Lab::new();
        let host = lab.never();
        let outer = host.admit(20 * G, silent).unwrap();
        let _first = host.admit_now(30 * G, silent).unwrap();
        let refused = host.admit_now(30 * G, silent).unwrap_err().to_string();
        assert!(
            refused.starts_with("this cap needs 30G and 2 running cap(s) have 50G of 70G"),
            "{refused}"
        );
        // It does not pass an older waiting cap either.
        let waiter = lab.waiter(60, Duration::from_secs(120));
        let refused = host.admit_now(20 * G, silent).unwrap_err().to_string();
        assert!(
            refused.contains("the 60G cap of pid 1 has waited 2m and goes first until 5m"),
            "{refused}"
        );
        drop(waiter);
        let _second = host.admit_now(20 * G, silent).unwrap();
        // The two that outlive the outer cap both count.
        drop(outer);
        let sizes: u64 = host.entries().unwrap().iter().map(|e| e.bytes).sum();
        assert_eq!(sizes, 50 * G);
    }

    #[test]
    fn a_share_lasts_until_the_last_cap_inside_ends() {
        let lab = Lab::new();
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
        let Admitted { share, id, .. } = outer.admitted();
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
            let lab = Lab::new();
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
            let say = |line: String| {
                // Nobody waits for the reader of the last line.
                let free = lab.never().gate().unwrap().is_some();
                assert_eq!(free, !line.starts_with("waiting"), "{line}");
                said.push(line);
            };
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
                assert!(line.contains(BUSY), "{said:?}");
            }
            let how = if now {
                "the host has room"
            } else {
                "joined the cap this one is in"
            };
            assert_eq!(
                said[2],
                format!("{how}; waited 130s, which --time does not count")
            );
        }
    }

    #[test]
    fn a_cap_inside_says_so_when_the_outer_one_ended_meanwhile() {
        let lab = Lab::new();
        let outer = lab.never().admit(60 * G, silent).unwrap();
        let (share, slice) = names(&outer);
        let held = RefCell::new(Some((outer, lab.never().gate().unwrap())));
        let polls = (90_000 / crate::POLL.as_millis()) as u32;
        let host = lab.host(move |n| {
            if n == polls {
                held.borrow_mut().take();
            }
        });
        let mut said = Vec::new();
        let nested = host.join(Some(&share), Some(&slice), |line| said.push(line));
        assert!(matches!(nested.unwrap(), Nested::Outside));
        assert_eq!(
            said[1..],
            ["the cap this one was in has ended; waited 90s, which --time does not count"]
        );
    }

    #[test]
    fn a_waiting_cap_blocks_later_ones_for_the_time_set() {
        let lab = Lab::new();
        let small = Entry {
            running: false,
            bytes: G,
            pid: 2,
            n: 0,
            since: lab.now.get(),
        };
        let blocked = |block_for, age| {
            let _older = lab.waiter(60, age);
            // One that asked later blocks nobody before it.
            let _later = (lab.never().bind)(&Entry { pid: 3, ..small }.name()).unwrap();
            let host = lab.never();
            host.settings.set(Settings {
                block_for,
                ..SETTINGS
            });
            match host.check(small).unwrap() {
                Ok(_) => false,
                Err(Wait::Behind { first, ahead }) => first.bytes == 60 * G && ahead == 1,
                Err(why) => panic!("{why:?}"),
            }
        };
        let (minute, ms) = (Duration::from_secs(60), Duration::from_millis(1));
        assert!(blocked(minute, minute - ms));
        assert!(!blocked(minute, minute));
        assert!(!blocked(Duration::ZERO, ms));
    }

    #[test]
    fn a_cap_with_room_checks_again_after_50_ms_per_cap_ahead_up_to_recheck() {
        for (ahead, report_ms, expected_ms) in [
            (1, 60_000, 50),
            (3, 60_000, 150),
            (19, 60_000, 950),
            (41, 60_000, 2000),
            (19, 100, 100),
            (19, 10, 50),
        ] {
            let lab = Lab::new();
            let start = lab.now.get();
            let older = (1..=ahead)
                .map(|age| lab.waiter(1, Duration::from_millis(age)))
                .collect::<Vec<_>>();
            let older = RefCell::new(older);
            let host = lab.host(move |n| {
                assert_eq!(n, 1);
                older.borrow_mut().clear();
            });
            host.settings.set(Settings {
                report_every: Duration::from_millis(report_ms),
                ..SETTINGS
            });
            host.admit(G, |_| ()).unwrap();
            assert_eq!(lab.now.get() - start, expected_ms);
        }
    }

    #[test]
    fn waiting_caps_start_oldest_first() {
        let lab = Lab::new();
        let start = lab.now.get();
        let running = lab.never().admit(70 * G, silent).unwrap();
        let older = lab.waiter(60, Duration::from_secs(10));
        let held = RefCell::new((Some(running), Some(older)));
        // There is room for the later, smaller one from the first pause on.
        let host = lab.host(move |n| match n {
            1 => drop(held.borrow_mut().0.take()),
            5 => drop(held.borrow_mut().1.take()),
            _ => assert!(n < 5),
        });
        let mut said = Vec::new();
        let _later = host.admit(G, |line| said.push(line)).unwrap();
        assert_eq!(lab.now.get() - start, 2000 + 4 * 50);
        assert!(said[1].starts_with("the host has room"), "{said:?}");
    }

    #[test]
    fn a_cap_behind_another_waits_for_recheck_when_free_memory_is_short() {
        let lab = Lab::new();
        let start = lab.now.get();
        let older = RefCell::new(Some(lab.waiter(1, Duration::from_secs(1))));
        lab.available.set(20 * G);
        let available = lab.available.clone();
        let host = lab.host(move |n| {
            assert_eq!(n, 1);
            older.borrow_mut().take();
            available.set(90 * G);
        });
        host.admit(G, |_| ()).unwrap();
        assert_eq!(lab.now.get() - start, 2000);
    }

    #[test]
    fn one_check_at_a_time() {
        let lab = Lab::new();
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
    fn a_signal_ends_a_wait_and_leaves_nothing_behind() {
        let lab = Lab::new();
        let running = lab.never().admit(40 * G, silent).unwrap();
        let signal = Rc::new(Cell::new(false));
        let stopping = || {
            let (sent, seen) = (signal.clone(), signal.clone());
            let mut host = lab.host(move |n| {
                assert!(n <= 3);
                sent.set(n == 3);
            });
            host.stopped = Box::new(move || seen.get());
            host
        };
        let e = stopping().admit(40 * G, |_| ()).unwrap_err();
        assert_eq!(e.to_string(), "stopped while it waited for the host");
        assert_eq!(lab.never().entries().unwrap(), [running.entry]);
        // While it waits for another cap's check, too.
        let (share, slice) = names(&running);
        let _gate = lab.never().gate().unwrap();
        let joined = stopping().join(Some(&share), Some(&slice), silent);
        assert!(joined.is_err());
        assert_eq!(lab.never().entries().unwrap(), [running.entry]);
    }

    #[test]
    fn a_signal_during_the_last_check_admits_nothing() {
        let lab = Lab::new();
        let outer = lab.never().admit(40 * G, silent).unwrap();
        let signal = Rc::new(Cell::new(false));
        // The settings read after the first pause make room, and the signal comes then.
        let (sent, seen) = (signal.clone(), signal.clone());
        let mut host = lab.host(|n| assert_eq!(n, 1));
        host.read = Box::new(move || {
            sent.set(true);
            Some(Settings {
                total: 80 * G,
                ..SETTINGS
            })
        });
        host.stopped = Box::new(move || seen.get());
        let mut said = 0;
        let e = host.admit(40 * G, |_| said += 1).unwrap_err();
        assert_eq!(e.to_string(), "stopped while it waited for the host");
        // It did not say that the host has room.
        assert_eq!(said, 1);
        assert_eq!(lab.never().entries().unwrap(), [outer.entry]);

        // A cap inside, when the check it waits for ends as the settings are read.
        signal.set(false);
        let (share, slice) = names(&outer);
        let gate = RefCell::new(lab.never().gate().unwrap());
        let (sent, seen) = (signal.clone(), signal);
        let mut host = lab.host(|n| assert_eq!(n, 1));
        host.read = Box::new(move || {
            gate.borrow_mut().take();
            sent.set(true);
            None
        });
        host.stopped = Box::new(move || seen.get());
        assert!(host.join(Some(&share), Some(&slice), silent).is_err());
        let names = lab.names.borrow();
        assert_eq!(names.iter().collect::<Vec<_>>(), [&outer.entry.name()]);
    }

    #[test]
    fn a_cap_in_a_sandbox_needs_the_slice_of_a_cap_with_a_share_around_it() {
        let lab = Lab::new();
        let outer = lab.never().admit(60 * G, silent).unwrap();
        let running = lab.never().entries().unwrap();
        let level = cap_level(&outer.admitted().id);
        let own = format!("/user.slice/app.slice/app-{level}.slice");
        let inside = [
            format!("{own}/run-u1.scope"),
            format!("{own}/app-{level}-hgl_ai_rec_0.slice/run-u2.scope"),
        ];
        for group in &inside {
            assert!(held(group, &running), "{group}");
            // The slice outlived its cap, and its share is free.
            assert!(!held(group, &[]), "{group}");
        }
        // A scope may have a limit of its own; the host's sum does not have it.
        for group in [
            "",
            "/user.slice/app.slice/run-u1.scope",
            &format!("/user.slice/app-{level}1.slice/run-u1.scope"),
            &format!("/user.slice/{level}.scope"),
        ] {
            assert!(!held(group, &running), "{group}");
        }
        // A cap that still waits has no share.
        let waiter = lab.waiter(60, Duration::from_secs(1));
        let group = format!("/app-{}.slice/a.scope", cap_level(&waiter.admitted().id));
        assert!(!held(&group, &lab.never().entries().unwrap()));
    }

    #[test]
    fn a_cap_no_host_state_can_hold_is_refused() {
        let lab = Lab::new();
        let refused = |host: Host, gib| host.admit(gib * G, silent).unwrap_err().to_string();
        assert_eq!(
            refused(lab.never(), 71),
            "a cap of 71G never fits this host: all caps together have 70G (cap.total_gib)"
        );
        let mut host = lab.never();
        host.ram = 36 * G;
        assert_eq!(
            refused(host, 68),
            "a cap of 68G never fits this host: it needs 37G available (20G cap.reserve_gib and 25% cap.start_percent) and the host has 36G"
        );
    }

    #[test]
    fn an_unreadable_host_admits_nothing() {
        let lab = Lab::new();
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
