//! Asking for a share: the wait for room, and the caps inside another.

use std::cell::Cell;
use std::fmt;
use std::io;
#[cfg(any(target_os = "macos", test))]
use std::path::Path;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use hgl_ai_kit::cap::Ask;

use super::entry::{Entry, INSIDE, V2_PREFIX, entries, next};
use super::memory::{available, host_ram};
#[cfg(any(target_os = "macos", test))]
use super::names::SandboxAdmission;
use super::names::{Files, Name, Names};
#[cfg(target_os = "linux")]
use super::names::{OLD_PREFIX, PREFIX, Sockets, parse_sockets_with_legacy};
use super::room::{Count, Hold, Settings, SharesSummary, Wait, room, sum, tenths, within_total};
#[cfg(any(target_os = "macos", test))]
use super::settings::SharesDir;
#[cfg(target_os = "linux")]
use super::settings::host_settings;
use crate::{Admitted, SLICED, cap_level, format_duration, format_size};

pub(super) const BUSY: &str = "another cap is being checked";

/// Why a cap is waiting for host admission (`cmd.cap.run.v3`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitWhy {
    Total,
    Available,
    Line,
    Check,
}

impl WaitWhy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Total => "total",
            Self::Available => "available",
            Self::Line => "line",
            Self::Check => "check",
        }
    }
}

/// Structured waiting report emitted on admission wait start and `report_every` (`cmd.cap.run.v3`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaitNotice {
    pub why: WaitWhy,
    pub ask: u64,
    pub counted: u64,
    pub total: u64,
    pub available: u64,
    pub ahead: u32,
    pub waited_ms: u64,
    pub text: String,
}

/// Why host admission did not grant a share.
#[derive(Debug)]
pub enum AdmitError {
    /// Refused by the admission rule (never fits, loose cap with no room, confined
    /// without an outer share): emits a v3 `result` with `admitted: false` and status 125.
    Refused { why: String, waited_ms: u64 },
    /// The host could not be read or a signal stopped the wait: emits an `error` line
    /// and status 125 with no `result`.
    Error(io::Error),
}

impl AdmitError {
    pub fn into_io(self) -> io::Error {
        match self {
            Self::Refused { why, .. } => io::Error::other(why),
            Self::Error(e) => e,
        }
    }
}

/// Memory of the host held for one cap until this is dropped or its process ends.
///
/// `_base` stays bound to `entry.base_name()` for the full lifetime of the share so
/// lockless and concurrent readers (`in_sandbox_v3`, `preview_nested`, `Host::check`,
/// `Host::join_inner`) never hit a visibility gap while `held_name` is replaced by
/// [`Share::holds`].
pub struct Share {
    pub(super) entry: Entry,
    slice_wait: Duration,
    held_step: u64,
    names: Rc<dyn Names>,
    _base: Name,
    held_name: Option<Name>,
}

impl fmt::Debug for Share {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Share")
            .field("entry", &self.entry)
            .field("slice_wait", &self.slice_wait)
            .field("held_step", &self.held_step)
            .finish()
    }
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

    /// How far held memory must move before this share updates its name.
    pub(crate) fn held_step(&self) -> u64 {
        self.held_step
    }

    /// Bytes this share currently says it holds.
    pub fn held(&self) -> u64 {
        self.entry.held
    }

    /// Highest held bytes this share currently reports.
    pub fn most(&self) -> u64 {
        self.entry.most
    }

    /// Update what this running share says it holds now (`now`) and its running peak
    /// (`most`). Keeps the initial base binding alive for the full lifetime of the share
    /// while replacing the secondary held binding, so concurrent readers never miss the
    /// share across hash-bucket or directory-scan races.
    pub fn holds(&mut self, now: u64, most: u64) -> io::Result<()> {
        let mut next = self.entry;
        next.held = now;
        next.most = most.max(now).max(self.entry.most);
        if next == self.entry {
            return Ok(());
        }
        let bound = self.names.bind(&next.name())?;
        self.entry = next;
        self.held_name = Some(bound);
        Ok(())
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
        return Ok(if entries(list()?)?.iter().any(|e| e.same_share(&outer)) {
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
    Ok(if entries(list()?)?.iter().any(|e| e.same_share(&outer)) {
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
    preview_nested_with(share, slice, read_shares_linux)
}

/// Read live share names on Linux without acquiring `gate` or binding any socket.
#[cfg(target_os = "linux")]
pub(crate) fn read_shares_linux() -> io::Result<Vec<String>> {
    let table = std::fs::read("/proc/net/unix")?;
    Ok(parse_sockets_with_legacy(&table, PREFIX, OLD_PREFIX))
}

/// Read live share names from a lock-file directory without acquiring `gate` or removing
/// stale files.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn read_shares_in(dir: &Path) -> io::Result<Vec<String>> {
    Files::new(dir).list_readonly()
}

/// Parse raw share names and compute both `size` and `held` sums for `cap health`.
pub(crate) fn summarize_share_names(
    names: Vec<String>,
    settings: &Settings,
    ram: Option<u64>,
) -> io::Result<SharesSummary> {
    let all = entries(names)?;
    Ok(SharesSummary::from_entries(&all, settings, ram))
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

/// Receives wait notices and optional wait-ended text (legacy callers print the latter;
/// v3 reports `waited_ms` in its final `result` line instead).
trait Reporter {
    fn wait(&mut self, notice: &WaitNotice);
    fn over(&mut self, _line: String) {}
}

struct PlainReporter<F>(F);

impl<F: FnMut(String)> Reporter for PlainReporter<F> {
    fn wait(&mut self, notice: &WaitNotice) {
        (self.0)(notice.text.clone());
    }

    fn over(&mut self, line: String) {
        (self.0)(line);
    }
}

struct NoticeReporter<F>(F);

impl<F: FnMut(&WaitNotice)> Reporter for NoticeReporter<F> {
    fn wait(&mut self, notice: &WaitNotice) {
        (self.0)(notice);
    }
}

/// Says that a cap waits, again after each [`Settings::report_every`], and when it ends.
struct Waiting<R> {
    /// Milliseconds since boot.
    start: u64,
    said: Option<u64>,
    reporter: R,
}

impl<R: Reporter> Waiting<R> {
    fn new(start: u64, reporter: R) -> Waiting<R> {
        Waiting {
            start,
            said: None,
            reporter,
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

    fn say(&mut self, now: u64, mut notice: WaitNotice, why_text: &str, settings: &Settings) {
        self.said = Some(now);
        let waited = self.waited(now);
        notice.waited_ms = now.saturating_sub(self.start);
        notice.text = format!(
            "waiting for memory for {waited}: {why_text} [cap: recheck {}, report_every {}, block_for {}]",
            format_duration(settings.recheck),
            format_duration(settings.report_every),
            format_duration(settings.block_for),
        );
        self.reporter.wait(&notice);
    }

    fn over(&mut self, now: u64, how: &str) {
        if self.said.is_some() {
            let waited = self.waited(now);
            self.reporter.over(format!(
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
    pub(super) names: Rc<dyn Names>,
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
        Self::with_names(Rc::new(Sockets::native()), default, read)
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
        Self::with_names(Rc::new(Files::new(dir)), default, read)
    }

    fn with_names(
        names: Rc<dyn Names>,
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
        Self::scripted_names(Rc::new(Sockets::new(format!("{space}/"))), settings)
    }

    /// A host with memory enough and lock-file shares in `dir`, for a process test.
    #[cfg(any(test, feature = "integration"))]
    #[doc(hidden)]
    pub fn scripted_in(dir: PathBuf, settings: Settings) -> Host {
        Self::scripted_names(Rc::new(Files::new(dir)), settings)
    }

    #[cfg(any(test, feature = "integration"))]
    fn scripted_names(names: Rc<dyn Names>, settings: Settings) -> Host {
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
        self.join_inner(share, slice, Ask::new(0), PlainReporter(say))
            .map(|(nested, _)| nested)
            .map_err(AdmitError::into_io)
    }

    /// [`Host::join`] with v3 structured wait notices and `waited_ms`.
    pub fn join_ask(
        &self,
        share: Option<&str>,
        slice: Option<&str>,
        ask: Ask,
        say: impl FnMut(&WaitNotice),
    ) -> Result<(Nested, u64), AdmitError> {
        self.join_inner(share, slice, ask, NoticeReporter(say))
    }

    fn join_inner(
        &self,
        share: Option<&str>,
        slice: Option<&str>,
        ask: Ask,
        reporter: impl Reporter,
    ) -> Result<(Nested, u64), AdmitError> {
        let Some(share) = share else {
            return Ok((Nested::Outside, 0));
        };
        let (name, sliced) = match share.strip_suffix(SLICED) {
            Some(name) => (name, true),
            None => (share, false),
        };
        let Some(outer) = Entry::parse(name).filter(|e| e.running) else {
            return Ok((Nested::Outside, 0));
        };
        if !sliced {
            let live = self
                .entries()
                .map_err(AdmitError::Error)?
                .iter()
                .any(|e| e.same_share(&outer));
            return Ok((if live { Nested::Loose } else { Nested::Outside }, 0));
        }
        let level = cap_level(&outer.id());
        let within = slice
            .and_then(|s| s.strip_suffix(".slice"))
            .is_some_and(|s| s.split('-').any(|l| l == level));
        if !within {
            return Ok((Nested::Outside, 0));
        }
        let start = (self.now)();
        let mut waited = false;
        let mut waiting = Waiting::new(start, reporter);
        let gate = loop {
            if let Some(gate) = self.gate().map_err(AdmitError::Error)? {
                break gate;
            }
            let (now, settings) = ((self.now)(), self.settings.get());
            if waiting.due(now, true, settings.report_every) {
                let expected = expected_bytes(ask, &settings);
                let total = match settings.count {
                    Count::Size => settings.total,
                    Count::Held => settings.effective_total(self.ram),
                };
                waiting.say(
                    now,
                    WaitNotice {
                        why: WaitWhy::Check,
                        ask: expected,
                        counted: 0,
                        total,
                        available: 0,
                        ahead: 0,
                        waited_ms: 0,
                        text: String::new(),
                    },
                    BUSY,
                    &settings,
                );
            }
            waited = true;
            self.rest(crate::POLL).map_err(AdmitError::Error)?;
        };
        // Under the gate no cap is admitted between the two steps, so the share is never
        // seen free if the outer cap ends there.
        let live = self
            .entries()
            .map_err(AdmitError::Error)?
            .iter()
            .any(|e| e.same_share(&outer));
        let nested = if live {
            let outer_name = if name.starts_with(V2_PREFIX) {
                outer.base_name()
            } else {
                name.to_owned()
            };
            let bind_name = format!("{INSIDE}{outer_name}/{}/{}", std::process::id(), next());
            Nested::Inside(Inside {
                _name: self.names.bind(&bind_name).map_err(AdmitError::Error)?,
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
        self.go_on().map_err(AdmitError::Error)?;
        let now = (self.now)();
        let waited_ms = if waited { now.saturating_sub(start) } else { 0 };
        waiting.over(now, how);
        Ok((nested, waited_ms))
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
        self.ask_inner(Ask::new(bytes), true, PlainReporter(say))
            .map(|(share, _)| share)
            .map_err(AdmitError::into_io)
    }

    /// [`Host::admit`] for a [`Nested::Loose`] cap: an error if the host cannot hold it
    /// now, as the outer cap may be waiting for it. It waits only for the check itself.
    pub fn admit_now(&self, bytes: u64, say: impl FnMut(String)) -> io::Result<Share> {
        self.ask_inner(Ask::new(bytes), false, PlainReporter(say))
            .map(|(share, _)| share)
            .map_err(AdmitError::into_io)
    }

    /// Wait until the host can hold `ask`, emitting v3 [`WaitNotice`] records and returning
    /// the held [`Share`] and total `waited_ms`.
    pub fn admit_ask(
        &self,
        ask: Ask,
        say: impl FnMut(&WaitNotice),
    ) -> Result<(Share, u64), AdmitError> {
        self.ask_inner(ask, true, NoticeReporter(say))
    }

    /// [`Host::admit_ask`] for a [`Nested::Loose`] cap: refuses immediately if no room.
    pub fn admit_ask_now(
        &self,
        ask: Ask,
        say: impl FnMut(&WaitNotice),
    ) -> Result<(Share, u64), AdmitError> {
        self.ask_inner(ask, false, NoticeReporter(say))
    }

    fn ask_inner(
        &self,
        ask: Ask,
        patient: bool,
        reporter: impl Reporter,
    ) -> Result<(Share, u64), AdmitError> {
        let start = (self.now)();
        let bytes = ask.limit;
        let initial_settings = self.settings.get();
        let mut entry = Entry {
            running: false,
            rank: ask.rank,
            limit: bytes,
            expect: expected_bytes(ask, &initial_settings),
            held: 0,
            most: 0,
            pid: std::process::id(),
            n: next(),
            since: start,
        };
        let mut queued: Option<(Name, u64)> = None;
        let mut waited = false;
        let mut waiting = Waiting::new(start, reporter);
        let mut alone_since: Option<u64> = None;
        let mut alone_key = (
            initial_settings.count,
            initial_settings.reserve,
            initial_settings.alone_percent,
            entry.expect,
        );
        loop {
            let settings = self.settings.get();
            entry.expect = expected_bytes(ask, &settings);
            let next_key = (
                settings.count,
                settings.reserve,
                settings.alone_percent,
                entry.expect,
            );
            if next_key != alone_key {
                alone_since = None;
                alone_key = next_key;
            }
            let never = match settings.count {
                Count::Size => {
                    if settings.counted(bytes) > settings.total {
                        let total = format_size(settings.total);
                        let by = settings.sum_of();
                        Some(format!("all caps together have {total} ({by})"))
                    } else if settings.needs(bytes) > self.ram {
                        let (needed, ram) = (settings.needed(bytes), tenths(self.ram, false));
                        Some(format!("it needs {needed} and the host has {ram}"))
                    } else {
                        None
                    }
                }
                Count::Held => {
                    let ram_usable = self.ram.saturating_sub(settings.reserve);
                    if entry.expect > settings.total {
                        let total = format_size(settings.total);
                        Some(format!(
                            "it expects {} and all caps together have {total} (cap.total_gib)",
                            tenths(entry.expect, true)
                        ))
                    } else if entry.expect > ram_usable {
                        Some(format!(
                            "it expects {} and host RAM less {} cap.reserve_gib is {}",
                            tenths(entry.expect, true),
                            format_size(settings.reserve),
                            tenths(ram_usable, false)
                        ))
                    } else {
                        None
                    }
                }
            };
            if let Some(why) = never {
                drop(queued.take());
                let size = format_size(bytes);
                let waited_ms = if waited {
                    (self.now)().saturating_sub(start)
                } else {
                    0
                };
                return Err(AdmitError::Refused {
                    why: format!("a cap of {size} never fits this host: {why}"),
                    waited_ms,
                });
            }
            let why = match self.check(entry).map_err(AdmitError::Error)? {
                Ok(share) => {
                    // Whoever reads the last line may be slow, and must not keep this cap
                    // in the queue, where it holds up later ones.
                    drop(queued.take());
                    self.go_on().map_err(AdmitError::Error)?;
                    let now = (self.now)();
                    let waited_ms = if waited { now.saturating_sub(start) } else { 0 };
                    waiting.over(now, "the host has room");
                    return Ok((share, waited_ms));
                }
                Err(why) => why,
            };
            let now = (self.now)();
            let busy = matches!(why, Wait::Busy);
            if !patient && !busy {
                let waited_ms = if waited { now.saturating_sub(start) } else { 0 };
                return Err(AdmitError::Refused {
                    why: format!(
                        "{}; inside a cap without a slice it cannot wait, as that one may wait for it",
                        self.explain(&entry, &why, now)
                    ),
                    waited_ms,
                });
            }
            match &why {
                Wait::Memory { alone: true, .. } => {
                    let since = *alone_since.get_or_insert(now);
                    let elapsed = Duration::from_millis(now.saturating_sub(since));
                    if elapsed >= settings.alone_wait {
                        drop(queued.take());
                        let waited_ms = now.saturating_sub(start);
                        return Err(AdmitError::Refused {
                            why: format!(
                                "waited {} alone on the host without enough available memory: {}",
                                format_duration(settings.alone_wait),
                                self.explain(&entry, &why, now),
                            ),
                            waited_ms,
                        });
                    }
                }
                Wait::Busy => {}
                Wait::Sum { .. } | Wait::Memory { alone: false, .. } | Wait::Behind { .. } => {
                    alone_since = None;
                }
            }
            if patient {
                match &queued {
                    None => {
                        let name = self.names.bind(&entry.name()).map_err(AdmitError::Error)?;
                        queued = Some((name, entry.expect));
                    }
                    Some((_, bound_expect)) if *bound_expect != entry.expect => {
                        let name = self.names.bind(&entry.name()).map_err(AdmitError::Error)?;
                        queued = Some((name, entry.expect));
                    }
                    Some(_) => {}
                }
            }
            if waiting.due(now, busy, settings.report_every) {
                let notice = self.notice(&entry, &why, &settings);
                let why_text = self.explain(&entry, &why, now);
                waiting.say(now, notice, &why_text, &settings);
            }
            let mut pause = why.pause(settings.recheck);
            if !busy {
                // A line that is due before the next check brings the check forward, so
                // that it says what holds then. The clock is read again, as whoever reads
                // the last line may have been slow.
                let now_after = (self.now)();
                let left = waiting.left(now_after, settings.report_every);
                pause = pause.min(left.max(crate::POLL));
                if let Some(since) = alone_since {
                    let elapsed = Duration::from_millis(now_after.saturating_sub(since));
                    let alone_left = settings.alone_wait.saturating_sub(elapsed);
                    pause = pause.min(alone_left.max(crate::POLL));
                }
            }
            waited = true;
            self.rest(pause).map_err(AdmitError::Error)?;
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
        let check = match within_total(&me, &all, self.ram, &settings) {
            Ok(check) => check,
            Err(why) => return Ok(Err(why)),
        };
        let available = (self.available)()?;
        if let Err(why) = room(&me, &all, available, check, now, &settings) {
            return Ok(Err(why));
        }
        self.hold(Entry {
            running: true,
            ..me
        })
        .map(Ok)
    }

    fn notice(&self, me: &Entry, why: &Wait, settings: &Settings) -> WaitNotice {
        let default_total = match settings.count {
            Count::Size => settings.total,
            Count::Held => settings.effective_total(self.ram),
        };
        let (wait_why, counted, total, available, ahead) = match why {
            Wait::Busy => (WaitWhy::Check, 0, default_total, 0, 0),
            Wait::Sum { counted, total, .. } => (WaitWhy::Total, *counted, *total, 0, 0),
            Wait::Memory {
                available,
                counted,
                total,
                ..
            } => (WaitWhy::Available, *counted, *total, *available, 0),
            Wait::Behind {
                ahead,
                available,
                counted,
                total,
                ..
            } => (WaitWhy::Line, *counted, *total, *available, *ahead),
        };
        WaitNotice {
            why: wait_why,
            ask: me.expect,
            counted,
            total,
            available,
            ahead,
            waited_ms: 0,
            text: String::new(),
        }
    }

    /// Why, by what the check itself read.
    fn explain(&self, me: &Entry, why: &Wait, now: u64) -> String {
        let settings = self.settings.get();
        let size = format_size(me.limit);
        match (settings.count, why) {
            (_, Wait::Busy) => format!("this cap needs {size}; {BUSY}"),
            (Count::Size, Wait::Behind { first: w, .. }) => format!(
                "this cap needs {size}; the {} cap of pid {} has waited {} and goes first until {} (cap.block_for)",
                format_size(w.limit),
                w.pid,
                format_duration(Duration::from_secs(w.age(now).as_secs())),
                format_duration(settings.block_for),
            ),
            (Count::Held, Wait::Behind { first: w, .. }) => format!(
                "this cap expects {}; the {} cap (rank {}) of pid {} has waited {} and goes first until {} (cap.block_for)",
                tenths(me.expect, true),
                tenths(w.expect, true),
                w.rank,
                w.pid,
                format_duration(Duration::from_secs(w.age(now).as_secs())),
                format_duration(settings.block_for),
            ),
            (Count::Size, Wait::Sum { running, .. }) => {
                let mut largest = running.clone();
                largest.sort_by_key(|e| std::cmp::Reverse(e.limit));
                let names: Vec<_> = largest
                    .iter()
                    .map(|e| format!("{} pid {}", format_size(e.limit), e.pid))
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
            (
                Count::Held,
                Wait::Sum {
                    running,
                    counted,
                    total,
                },
            ) => {
                let mut largest = running.clone();
                largest.sort_by_key(|e| std::cmp::Reverse(Hold::from_entry(e).charged));
                let names: Vec<_> = largest
                    .iter()
                    .map(|e| {
                        let hold = Hold::from_entry(e);
                        format!(
                            "{} ({} expect) pid {}",
                            tenths(hold.charged, true),
                            tenths(e.expect, true),
                            e.pid
                        )
                    })
                    .collect();
                format!(
                    "this cap expects {} and {} running cap(s) count {} of {} (cap.count=held): {}",
                    tenths(me.expect, true),
                    running.len(),
                    tenths(*counted, true),
                    tenths(*total, false),
                    names.join(", "),
                )
            }
            (Count::Size, Wait::Memory { available, .. }) => format!(
                "a cap of {} needs {} and the host has {}",
                tenths(me.limit, true),
                settings.needed(me.limit),
                tenths(*available, false),
            ),
            (
                Count::Held,
                Wait::Memory {
                    available,
                    need,
                    alone: true,
                    ..
                },
            ) => format!(
                "a cap expecting {} needs {} available alone ({} cap.reserve_gib and {}% cap.alone_percent) and the host has {}",
                tenths(me.expect, true),
                tenths(*need, true),
                format_size(settings.reserve),
                settings.alone_percent,
                tenths(*available, false),
            ),
            (
                Count::Held,
                Wait::Memory {
                    available,
                    need,
                    alone: false,
                    holdback,
                    ..
                },
            ) => {
                if *holdback > 0 {
                    format!(
                        "a cap expecting {} needs {} available ({} cap.reserve_gib, {} held-back growth and {} expectation) and the host has {}",
                        tenths(me.expect, true),
                        tenths(*need, true),
                        format_size(settings.reserve),
                        tenths(*holdback, true),
                        tenths(me.expect, true),
                        tenths(*available, false),
                    )
                } else {
                    format!(
                        "a cap expecting {} needs {} available ({} cap.reserve_gib and {} expectation) and the host has {}",
                        tenths(me.expect, true),
                        tenths(*need, true),
                        format_size(settings.reserve),
                        tenths(me.expect, true),
                        tenths(*available, false),
                    )
                }
            }
        }
    }

    pub(super) fn hold(&self, entry: Entry) -> io::Result<Share> {
        let settings = self.settings.get();
        let base_name = entry.base_name();
        let _base = self.names.bind(&base_name)?;
        let held_name = if entry.held != 0 || entry.most != 0 {
            Some(self.names.bind(&entry.name())?)
        } else {
            None
        };
        Ok(Share {
            _base,
            held_name,
            slice_wait: settings.slice_wait,
            held_step: settings.held_step,
            names: Rc::clone(&self.names),
            entry,
        })
    }

    /// Every live cap of the host, waiting or running. A running one is live as long as
    /// a cap inside it is, and counts once.
    pub(super) fn entries(&self) -> io::Result<Vec<Entry>> {
        entries(self.names.list()?)
    }
}

fn expected_bytes(ask: Ask, settings: &Settings) -> u64 {
    match ask.expect {
        Some(expect) => expect.min(ask.limit),
        None => settings.counted(ask.limit),
    }
}

/// Whether a [`confined`](super::confined) cap may run: only in the slice of a cap that
/// has a share of the host. Its cgroup tells, as nothing in a sandbox can leave that one,
/// whatever became of the environment. A memory limit alone does not count: nobody has
/// counted it for the host.
#[cfg(target_os = "linux")]
pub fn in_sandbox_v3() -> Result<(), AdmitError> {
    let group = crate::cgroup_of("self").unwrap_or_default();
    let table = std::fs::read("/proc/net/unix").map_err(AdmitError::Error)?;
    let all = entries(parse_sockets_with_legacy(&table, PREFIX, OLD_PREFIX))
        .map_err(AdmitError::Error)?;
    if held(&group, &all) {
        return Ok(());
    }
    Err(AdmitError::Refused {
        why: "in this sandbox a cap can take no share of the host, and it has no slice of a cap with one around it".into(),
        waited_ms: 0,
    })
}

/// [`in_sandbox_v3`] as an [`io::Result`].
#[cfg(target_os = "linux")]
pub fn in_sandbox() -> io::Result<()> {
    in_sandbox_v3().map_err(AdmitError::into_io)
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
