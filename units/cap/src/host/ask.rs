//! Asking for a share: the wait for room, and the caps inside another.

use std::cell::Cell;
use std::io;
#[cfg(any(target_os = "macos", test))]
use std::path::Path;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use super::entry::{Entry, INSIDE, entries, next};
use super::memory::{available, host_ram};
#[cfg(any(target_os = "macos", test))]
use super::names::SandboxAdmission;
use super::names::{Files, Name, Names};
#[cfg(target_os = "linux")]
use super::names::{PREFIX, Sockets, parse_sockets};
use super::room::{Settings, Wait, room, sum, tenths, within_total};
#[cfg(any(target_os = "macos", test))]
use super::settings::SharesDir;
#[cfg(target_os = "linux")]
use super::settings::host_settings;
use crate::{Admitted, SLICED, cap_level, format_duration, format_size};

pub(super) const BUSY: &str = "another cap is being checked";

/// Memory of the host held for one cap until this is dropped or its process ends.
#[derive(Debug)]
pub struct Share {
    pub(super) entry: Entry,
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
/// or binding any name.
fn preview_nested_with(
    share: Option<&str>,
    slice: Option<&str>,
    list: impl FnOnce() -> io::Result<Vec<String>>,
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
        return Ok(if entries(list()?)?.contains(&outer) {
            PreviewNested::Loose
        } else {
            PreviewNested::Outside
        });
    }
    let level = cap_level(&outer.id());
    let within = slice
        .and_then(|s| s.strip_suffix(".slice"))
        .is_some_and(|s| s.split('-').any(|l| l == level));
    if !within {
        return Ok(PreviewNested::Outside);
    }
    Ok(if entries(list()?)?.contains(&outer) {
        PreviewNested::Inside
    } else {
        PreviewNested::Outside
    })
}

/// Inspect whether this process is nested in a live outer cap without acquiring `gate`
/// or binding any abstract socket.
#[cfg(target_os = "linux")]
pub(crate) fn preview_nested(
    share: Option<&str>,
    slice: Option<&str>,
) -> io::Result<PreviewNested> {
    preview_nested_with(share, slice, || {
        let table = std::fs::read("/proc/net/unix")?;
        Ok(parse_sockets(&table, PREFIX))
    })
}

/// Inspect whether this process is nested in a live outer cap in lock-file directory `dir`
/// without acquiring `gate`, binding any name, or modifying stale files.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn preview_nested_in(
    dir: &Path,
    share: Option<&str>,
    slice: Option<&str>,
) -> io::Result<PreviewNested> {
    let files = Files::new(dir);
    preview_nested_with(share, slice, || files.list_readonly())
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

/// The host's settings now; `None` if they cannot be read.
type Read = dyn Fn() -> Option<Settings>;

/// The host's memory, and the caps that share it.
pub struct Host {
    /// Physical memory installed on the host, in bytes.
    pub(super) ram: u64,
    pub(super) read: Box<Read>,
    /// The settings in force: the last good ones read.
    pub(super) settings: Cell<Settings>,
    /// Available memory on the host, in bytes.
    pub(super) available: Box<dyn Fn() -> io::Result<u64>>,
    pub(super) names: Box<dyn Names>,
    /// Milliseconds since boot, the same for every process.
    pub(super) now: Box<dyn Fn() -> u64>,
    pub(super) pause: Box<dyn Fn(Duration)>,
    /// Whether a signal asked this process to stop.
    pub(super) stopped: Box<dyn Fn() -> bool>,
}

impl Host {
    /// This host (Linux abstract sockets). A waiting cap calls `read` again before each
    /// check, so a change needs no restart; while it gives `None` the last settings hold,
    /// at first `default`.
    #[cfg(target_os = "linux")]
    pub fn native(
        default: Settings,
        read: impl Fn() -> Option<Settings> + 'static,
    ) -> io::Result<Host> {
        Self::with_names(Box::new(Sockets::new(PREFIX)), default, read)
    }

    /// This host, with share names held as lock files in `dir`.
    pub fn native_in(
        dir: PathBuf,
        default: Settings,
        read: impl Fn() -> Option<Settings> + 'static,
    ) -> io::Result<Host> {
        if !std::fs::metadata(&dir)?.is_dir() {
            return Err(io::Error::other(format!(
                "cap.shares_dir is not a directory: {}",
                dir.display()
            )));
        }
        Self::with_names(Box::new(Files::new(dir)), default, read)
    }

    fn with_names(
        names: Box<dyn Names>,
        default: Settings,
        read: impl Fn() -> Option<Settings> + 'static,
    ) -> io::Result<Host> {
        Ok(Host {
            names,
            ram: host_ram()?,
            settings: Cell::new(read().unwrap_or(default)),
            read: Box::new(read),
            available: Box::new(available),
            now: Box::new(since_boot),
            pause: Box::new(pause),
            stopped: Box::new(crate::signalled),
        })
    }

    /// A host with memory enough and caps of its own, for a process test. It checks again
    /// without a pause.
    #[cfg(all(target_os = "linux", any(test, feature = "integration")))]
    #[doc(hidden)]
    pub fn scripted(space: &str, settings: Settings) -> Host {
        Self::scripted_names(Box::new(Sockets::new(format!("{space}/"))), settings)
    }

    /// A host with memory enough and lock-file shares in `dir`, for a process test.
    #[cfg(any(test, feature = "integration"))]
    #[doc(hidden)]
    pub fn scripted_in(dir: PathBuf, settings: Settings) -> Host {
        Self::scripted_names(Box::new(Files::new(dir)), settings)
    }

    #[cfg(any(test, feature = "integration"))]
    fn scripted_names(names: Box<dyn Names>, settings: Settings) -> Host {
        Host {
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
                _name: self.names.bind(&name)?,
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
    pub(super) fn gate(&self) -> io::Result<Option<Name>> {
        match self.names.bind("gate") {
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
                queued = Some(self.names.bind(&entry.name())?);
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
    pub(super) fn check(&self, me: Entry) -> io::Result<Result<Share, Wait>> {
        let Some(_gate) = self.gate()? else {
            return Ok(Err(Wait::Busy));
        };
        let settings = self.settings.get();
        let now = (self.now)();
        let all = self.entries()?;
        if let Err(why) = within_total(&me, &all, &settings) {
            return Ok(Err(why));
        }
        let available = (self.available)()?;
        if let Err(why) = room(&me, &all, available, now, &settings) {
            return Ok(Err(why));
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

    pub(super) fn hold(&self, entry: Entry) -> io::Result<Share> {
        Ok(Share {
            _name: self.names.bind(&entry.name())?,
            slice_wait: self.settings.get().slice_wait,
            entry,
        })
    }

    /// Every live cap of the host, waiting or running. A running one is live as long as
    /// a cap inside it is, and counts once.
    pub(super) fn entries(&self) -> io::Result<Vec<Entry>> {
        entries(self.names.list()?)
    }
}

/// Whether a [`confined`](super::confined) cap may run: only in the slice of a cap that
/// has a share of the host. Its cgroup tells, as nothing in a sandbox can leave that one,
/// whatever became of the environment. A memory limit alone does not count: nobody has
/// counted it for the host.
#[cfg(target_os = "linux")]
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

/// Whether a Seatbelt-confined macOS cap has a live outer cap share in `SHARE_ENV`.
#[cfg(any(target_os = "macos", test))]
pub fn in_sandbox_share(share: Option<&str>) -> io::Result<()> {
    let valid = share
        .map(|s| s.strip_suffix(SLICED).unwrap_or(s))
        .and_then(Entry::parse)
        .is_some_and(|e| e.running);
    if valid {
        return Ok(());
    }
    Err(io::Error::other(
        "in this sandbox a cap can take no share of the host, and it has no outer cap share around it",
    ))
}

/// Resolved macOS admission mode from `POOLED_ENV`, `[cap] shares_dir`, Seatbelt
/// confinement, and `HGL_AI_CAP_SHARE`.
#[cfg(any(target_os = "macos", test))]
#[derive(Debug, PartialEq, Eq)]
pub enum MacOsDecision {
    /// `HGL_AI_STEP_POOLED` is set: asks for nothing.
    Pooled,
    /// `cap.shares_dir` is unset (and not hidden by Seatbelt): admission is off.
    Unset,
    /// Confined in Seatbelt inside an admitted outer cap (`HGL_AI_CAP_SHARE`).
    InsideSandbox,
    /// Confined in Seatbelt without a valid outer share while `shares_dir` is denied or hidden.
    SandboxRefused(String),
    /// Invalid or unreadable `cap.shares_dir`.
    Invalid(String),
    /// Active admission using lock files in this directory.
    Active(PathBuf),
}

/// Decide macOS admission mode so `admit()` and `--dry-run` follow the exact same rules.
#[cfg(any(target_os = "macos", test))]
pub fn macos_decision(
    pooled: bool,
    shares_dir: SharesDir,
    confined: bool,
    dir_confined: impl FnOnce(&Path) -> bool,
    sandbox_admission: SandboxAdmission,
    share: Option<&str>,
) -> MacOsDecision {
    if pooled {
        return MacOsDecision::Pooled;
    }
    let held_in_sandbox = || {
        if sandbox_admission == SandboxAdmission::Held {
            return MacOsDecision::InsideSandbox;
        }
        match in_sandbox_share(share) {
            Ok(()) => MacOsDecision::InsideSandbox,
            Err(e) => MacOsDecision::SandboxRefused(e.to_string()),
        }
    };
    match shares_dir {
        SharesDir::Set(dir) => {
            if dir_confined(&dir) {
                held_in_sandbox()
            } else {
                MacOsDecision::Active(dir)
            }
        }
        SharesDir::Unset => {
            if confined
                && (sandbox_admission == SandboxAdmission::Held || in_sandbox_share(share).is_ok())
            {
                MacOsDecision::InsideSandbox
            } else {
                MacOsDecision::Unset
            }
        }
        SharesDir::Missing | SharesDir::Denied(_) if confined => {
            if sandbox_admission == SandboxAdmission::Held || in_sandbox_share(share).is_ok() {
                MacOsDecision::InsideSandbox
            } else if sandbox_admission == SandboxAdmission::Unset {
                MacOsDecision::Unset
            } else {
                held_in_sandbox()
            }
        }
        SharesDir::Missing => MacOsDecision::Unset,
        SharesDir::Denied(msg) | SharesDir::Invalid(msg) => MacOsDecision::Invalid(msg),
    }
}

/// Whether the cgroup path `group` is in the slice of one of the `running` caps.
#[cfg(any(target_os = "linux", test))]
pub(super) fn held(group: &str, running: &[Entry]) -> bool {
    let slices = group
        .split('/')
        .filter_map(|dir| dir.strip_suffix(".slice"));
    let levels: Vec<&str> = slices.flat_map(|slice| slice.split('-')).collect();
    running
        .iter()
        .any(|e| e.running && levels.contains(&cap_level(&e.id()).as_str()))
}

/// For the slice of a cap without a share: an id as [`Entry::id`] makes it, and
/// [`Settings::slice_wait`].
#[cfg(target_os = "linux")]
pub(crate) fn unshared() -> (String, Duration) {
    let file = hgl_ai_kit::settings::default_path().ok();
    let (default, read) = host_settings(file);
    let id = format!("{}_{}_{}", std::process::id(), next(), since_boot());
    (id, read().unwrap_or(default).slice_wait)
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
    hgl_ai_kit::clock::host_monotonic()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}
