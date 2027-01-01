//! The service that keeps deletion markers out of each bucket of the hub, on the hub's host
//! (hgl-ai#7911). It goes over the buckets in turn with the kit's sweep, then runs the passes
//! of [`maintenance`]. Nothing else is done with the administrator's key here.
use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context as _, Result, ensure};
use async_nats::jetstream::{Context, ErrorCode, context::GetStreamErrorKind};
use hgl_ai_kit::{
    Check, Clock, ScriptedClock, Time, UtcClock,
    clock::utc_stamp,
    hub::nats::{
        bucket,
        maintenance::{BucketMaintenance, Family, Resume, Sweep, Swept},
    },
    testing::layout::Layout,
};
use serde::{Deserialize, Serialize};
use tokio::{
    signal::unix::{SignalKind, signal},
    time::Instant,
};

use crate::{
    client::Host,
    components, files,
    maintenance::{self, Pass},
    managed::Managed,
    plan,
};

/// The name of the service, after which its file and its log are called.
pub const ROLE: &str = "sweep";
pub const SERVICE: &str = "hgl-v3-sweep.service";
/// The settings, beside the hub's configuration. Without it the defaults hold.
pub const FILE: &str = "sweep.toml";
/// What `doctor` reads of the service, in the login's home.
const RECORD: &str = ".local/state/hgl-v3/sweep.json";

const DAY: Duration = Duration::from_secs(86_400);
/// After which the kit takes the lock of a sweep that stopped.
const RECOVER: Duration = Duration::from_secs(600);
/// Records of one call of the sweep at most. It purges one key for each at most, and never
/// more than the settings allow in a second.
const RECORDS: u32 = 100;
/// The same of a pass, which asks the hub up to five things for each record, one by one.
const PASS_RECORDS: u32 = 10;
/// How long a stop waits for the call under way, which is not cut off: that would leave the
/// bucket's lock. It is more than a call takes whose every answer is the slowest one that is
/// still taken, see the test `a_stop_waits_for_the_longest_call`.
pub const STOP: Duration = Duration::from_secs(600);
/// Between two calls at least, so that the services and other commands get their turn.
const GAP: Duration = Duration::from_millis(50);
/// Until the hub's directory is asked for again, which another command has alone.
const AGAIN: Duration = Duration::from_secs(1);
/// Before each round, which is the allowance that a service before this one, or a round that
/// failed, may have used.
const ALLOWANCE: Duration = Duration::from_secs(1);

/// `[sweep]` of the hub's profile.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// The age at which a marker goes.
    marker_hours: u32,
    /// Over all buckets.
    purges_a_second: u32,
    /// Between two rounds.
    pause_seconds: u32,
    /// Units whose buckets are left alone.
    leave_out: BTreeSet<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            marker_hours: 24,
            purges_a_second: 100,
            pause_seconds: 600,
            leave_out: BTreeSet::new(),
        }
    }
}

impl Settings {
    /// Those in the text of [`FILE`], if it is there.
    pub fn of(text: Option<&str>) -> Result<Self> {
        let found = text.map(toml::from_str).transpose();
        let found = found.map_err(|_| anyhow::anyhow!("invalid {FILE} of the hub"))?;
        Ok(found.unwrap_or_default())
    }

    fn read(managed: &Managed, base: &Path) -> Result<Self> {
        Self::of(managed.read(&base.join("nats").join(FILE))?.as_deref())
    }

    pub fn validate(&self) -> Result<()> {
        for (name, given, range) in [
            // The kit takes none younger than twelve hours.
            ("marker_hours", self.marker_hours, 12..=8760),
            ("purges_a_second", self.purges_a_second, 10..=1000),
            // Doctor warns after a day without a round.
            ("pause_seconds", self.pause_seconds, 1..=43_200),
        ] {
            ensure!(
                range.contains(&given),
                "{name} of [sweep] is {given} and must be {} to {}",
                range.start(),
                range.end()
            );
        }
        let layout = crate::hub::contracts()?;
        let known: BTreeSet<_> = plan::with_buckets(&layout).collect();
        for unit in &self.leave_out {
            ensure!(
                known.contains(unit),
                "leave_out of [sweep] names {unit}, which has no bucket"
            );
        }
        Ok(())
    }

    fn records(&self) -> u32 {
        self.purges_a_second.min(RECORDS)
    }

    /// How long so many purges are to take.
    fn time_of(&self, purges: u64) -> Duration {
        Duration::from_secs_f64(purges as f64 / f64::from(self.purges_a_second))
    }
}

/// What the service keeps for `doctor`.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Record {
    buckets: BTreeMap<String, Bucket>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Bucket {
    /// From when on the service was to sweep it.
    since: Time,
    /// When the sweep last came to its end.
    swept: Option<Time>,
    /// What stopped its last turn.
    trouble: Option<String>,
}

#[derive(Debug, Clone, Copy, Default)]
struct Size {
    keys: u64,
    messages: u64,
    bytes: u64,
}

/// What one call of the kit's sweep did, with the place where the next one goes on.
struct Page<P> {
    next: P,
    end: bool,
    families: BTreeMap<String, Family>,
    markers: u64,
    lock_kept: bool,
}

impl From<Swept> for Page<Resume> {
    fn from(swept: Swept) -> Self {
        Self {
            next: swept.next,
            end: swept.end,
            families: swept.families,
            markers: swept.keys,
            lock_kept: swept.lock_kept,
        }
    }
}

/// The hub as the service uses it.
trait Buckets {
    type Place: Copy;
    fn settings(&self) -> Result<Settings>;
    async fn size(&self, unit: &str) -> Result<Size>;
    async fn sweep(
        &self,
        unit: &str,
        how: Sweep,
        from: Option<Self::Place>,
    ) -> Result<Page<Self::Place>>;
    /// One page of `pass`, and how many records went.
    async fn reclaim(&self, pass: &mut Pass<'_>, records: usize) -> Result<u64>;
    fn keep(&self, record: &Record) -> Result<()>;
    fn say(&self, line: &str);
    /// Whether another version has the place of this program.
    fn replaced(&self) -> bool;
}

/// Why the service ends.
#[derive(Debug)]
enum End {
    Asked,
    Failed(anyhow::Error),
}

impl From<anyhow::Error> for End {
    fn from(e: anyhow::Error) -> Self {
        Self::Failed(e)
    }
}

/// One bucket, and where the sweep is in it.
struct Turn<'a, P> {
    unit: &'a str,
    place: Option<P>,
    passes: Vec<Pass<'a>>,
    /// What was read until the sweep first came to its end.
    families: Option<BTreeMap<String, Family>>,
    /// Its size before the first call.
    before: Option<Size>,
    /// Markers since the last line of the log on it, and the records that each pass purged.
    markers: u64,
    passed: BTreeMap<&'static str, u64>,
    said: Option<Instant>,
}

struct Service<'a, B: Buckets, S> {
    hub: B,
    clock: &'a dyn Clock,
    /// Ready once the service is to end. It is asked only between two calls.
    stop: S,
    stopped: bool,
    turns: Vec<Turn<'a, B::Place>>,
    record: Record,
}

impl<'a, B: Buckets, S: Future<Output = ()> + Unpin> Service<'a, B, S> {
    fn new(
        hub: B,
        clock: &'a dyn Clock,
        stop: S,
        units: &[&'a str],
        mut record: Record,
    ) -> Result<Self> {
        record.buckets.retain(|unit, _| units.contains(&&**unit));
        let turns = units.iter().map(|&unit| {
            Ok(Turn {
                unit,
                place: None,
                passes: maintenance::passes(&[unit])?,
                families: Some(BTreeMap::new()),
                before: None,
                markers: 0,
                passed: BTreeMap::new(),
                said: None,
            })
        });
        Ok(Self {
            turns: turns.collect::<Result<_>>()?,
            hub,
            clock,
            stop,
            stopped: false,
            record,
        })
    }

    async fn run(&mut self) -> Result<()> {
        loop {
            match self.round().await {
                Ok(()) if self.hub.replaced() => {
                    self.say("another version is installed, which starts next");
                    return Ok(());
                }
                Ok(()) => {}
                Err(End::Asked) => return Ok(()),
                Err(End::Failed(e)) => return Err(e),
            }
            let pause = self.hub.settings()?.pause_seconds;
            if self.wait(Duration::from_secs(pause.into())).await.is_err() {
                return Ok(());
            }
        }
    }

    fn say(&self, line: &str) {
        self.hub
            .say(&format!("{} {line}", utc_stamp(self.clock.now())));
    }

    async fn wait(&mut self, time: Duration) -> Result<(), End> {
        if !self.stopped {
            tokio::select! {
                biased;
                () = &mut self.stop => self.stopped = true,
                () = tokio::time::sleep(time) => return Ok(()),
            }
        }
        Err(End::Asked)
    }

    /// After a call that did so many purges. When in the call is not known, so its own time
    /// does not count, and no second has more than its allowance.
    async fn pace(&mut self, settings: &Settings, purges: u64) -> Result<(), End> {
        self.wait(settings.time_of(purges).max(GAP)).await
    }

    /// Put each bucket that is to be swept on record, also one whose turn never comes.
    fn track(&mut self, settings: &Settings) {
        let since = self.clock.now();
        for turn in &self.turns {
            if settings.leave_out.contains(turn.unit) {
                self.record.buckets.remove(turn.unit);
                continue;
            }
            let bucket = self.record.buckets.entry(turn.unit.to_owned());
            bucket.or_insert(Bucket {
                since,
                swept: None,
                trouble: None,
            });
        }
        self.keep();
    }

    async fn round(&mut self) -> Result<(), End> {
        let settings = self.hub.settings()?;
        self.track(&settings);
        self.wait(ALLOWANCE).await?;
        // The one that waits longest comes first, so a service that is often started again
        // gets to each.
        let record = &self.record.buckets;
        self.turns
            .sort_by_key(|turn| record.get(turn.unit).and_then(|b| b.swept));
        for i in 0..self.turns.len() {
            // Read at each bucket, so that a change does not wait for a long round.
            let settings = self.hub.settings()?;
            self.track(&settings);
            let unit = self.turns[i].unit;
            if settings.leave_out.contains(unit) {
                continue;
            }
            let trouble = match self.turn(i, &settings).await {
                Ok(()) => None,
                Err(End::Asked) => return Err(End::Asked),
                // The others go on.
                Err(End::Failed(e)) => Some(format!("{e:#}")),
            };
            let bucket = self.record.buckets.get_mut(unit).expect("tracked above");
            let news = trouble
                .clone()
                .filter(|t| bucket.trouble.as_ref() != Some(t));
            bucket.trouble = trouble;
            if let Some(news) = news {
                self.say(&format!("{unit}: passed over: {news}"));
            }
            self.keep();
            if self.record.buckets[unit].trouble.is_some() {
                // What a call that failed had purged is not known.
                self.wait(ALLOWANCE).await?;
            }
        }
        Ok(())
    }

    fn keep(&self) {
        if let Err(e) = self.hub.keep(&self.record) {
            self.say(&format!("doctor will not know of this round: {e:#}"));
        }
    }

    async fn turn(&mut self, i: usize, settings: &Settings) -> Result<(), End> {
        let unit = self.turns[i].unit;
        if self.turns[i].before.is_none() {
            self.turns[i].before = Some(self.size(unit).await?);
        }
        let how = Sweep {
            min_age: Duration::from_secs(u64::from(settings.marker_hours) * 3600),
            recover_after: RECOVER,
            records: (settings.records() as usize)
                .try_into()
                .expect("at least one"),
        };
        let lock_kept = loop {
            let page = match self.hub.sweep(unit, how, self.turns[i].place).await {
                Err(e) if in_use(&e) => {
                    self.wait(AGAIN).await?;
                    continue;
                }
                page => page?,
            };
            let turn = &mut self.turns[i];
            turn.place = Some(page.next);
            turn.markers += page.markers;
            if let Some(families) = &mut turn.families {
                for (name, read) in page.families {
                    let family = families.entry(name).or_default();
                    family.records += read.records;
                    family.bytes += read.bytes;
                }
            }
            self.pace(settings, page.markers).await?;
            if page.end {
                break page.lock_kept;
            }
        };
        let now = self.clock.now();
        let bucket = self
            .record
            .buckets
            .get_mut(unit)
            .expect("made by the round");
        bucket.swept = Some(now);
        // They need the lock for themselves, and it is known to stay.
        let passes = if lock_kept {
            Ok(())
        } else {
            self.passes(i, settings).await
        };
        if matches!(passes, Err(End::Asked)) {
            return passes;
        }
        let left = (lock_kept || passes.is_err()).then_some("passes not finished");
        self.report(i, left).await?;
        passes
    }

    async fn size(&mut self, unit: &str) -> Result<Size, End> {
        loop {
            match self.hub.size(unit).await {
                Err(e) if in_use(&e) => self.wait(AGAIN).await?,
                size => return Ok(size?),
            }
        }
    }

    /// Each pass once to its end.
    async fn passes(&mut self, i: usize, settings: &Settings) -> Result<(), End> {
        for p in 0..self.turns[i].passes.len() {
            loop {
                let turn = &mut self.turns[i];
                let pass = &mut turn.passes[p];
                let records = settings.purges_a_second.min(PASS_RECORDS);
                let purged = match self.hub.reclaim(pass, records as usize).await {
                    Err(e) if in_use(&e) => {
                        self.wait(AGAIN).await?;
                        continue;
                    }
                    purged => purged?,
                };
                *turn.passed.entry(pass.kind()).or_default() += purged;
                let end = pass.cursor.is_none();
                // It says what went, and not how often it asked for a purge.
                self.pace(settings, records.into()).await?;
                if end {
                    break;
                }
            }
        }
        Ok(())
    }

    /// The line on a bucket, after its first whole turn and then once a day.
    async fn report(&mut self, i: usize, left: Option<&str>) -> Result<(), End> {
        if self.turns[i].said.is_some_and(|at| at.elapsed() < DAY) {
            return Ok(());
        }
        let unit = self.turns[i].unit;
        let now = self.size(unit).await?;
        let turn = &mut self.turns[i];
        let markers = std::mem::take(&mut turn.markers);
        turn.said = Some(Instant::now());
        let families = turn.families.take();
        let earlier = turn.before.replace(now).unwrap_or_default();
        let (keys, messages, bytes) = (now.keys, now.messages, now.bytes);
        let mut line = format!(
            "{unit}: {keys} keys ({} before), {messages} messages, {bytes} bytes, {markers} \
             markers purged",
            earlier.keys
        );
        for (pass, records) in std::mem::take(&mut turn.passed) {
            line += &format!(", {records} records purged by {pass}");
        }
        if let Some(left) = left {
            line += &format!(", {left}");
        }
        if let Some(families) = families {
            line += &format!("; read {}", shown(families));
        }
        self.say(&line);
        Ok(())
    }
}

fn shown(families: BTreeMap<String, Family>) -> String {
    let mut all: Vec<_> = families.into_iter().collect();
    all.sort_by_key(|(_, f)| std::cmp::Reverse(f.records));
    let named = all.iter().map(|(name, f)| {
        let (records, bytes) = (f.records, f.bytes);
        format!("{name} {records} records {bytes} bytes")
    });
    let out: Vec<_> = named.collect();
    if out.is_empty() {
        return "no record old enough".into();
    }
    out.join(", ")
}

/// Another command, such as apply or doctor, has the hub's directory for itself. That is no
/// failure of a bucket.
fn in_use(e: &anyhow::Error) -> bool {
    matches!(
        e.downcast_ref::<std::fs::TryLockError>(),
        Some(std::fs::TryLockError::WouldBlock)
    )
}

/// The installed hub. `connect` gives a new connection with what keeps an apply or a restore
/// out meanwhile, so neither outlives a call.
struct Installed<'a, C> {
    home: &'a Path,
    connect: C,
    clock: &'a dyn Clock,
    program: Option<(PathBuf, (u64, u64))>,
}

fn identity(path: &Path) -> Option<(u64, u64)> {
    path.metadata().ok().map(|m| (m.dev(), m.ino()))
}

impl<'a, C: AsyncFn() -> Result<(files::DirectoryLock, Context)>> Installed<'a, C> {
    fn new(home: &'a Path, connect: C, clock: &'a dyn Clock) -> Self {
        let program = std::env::current_exe().ok();
        Self {
            home,
            connect,
            clock,
            program: program.and_then(|path| Some((path.clone(), identity(&path)?))),
        }
    }

    // It pins the directories that it has seen, so it does not last either.
    fn managed(&self) -> Managed {
        Managed::new(self.home, unsafe { libc::geteuid() })
    }
}

impl<C: AsyncFn() -> Result<(files::DirectoryLock, Context)>> Buckets for Installed<'_, C> {
    type Place = Resume;

    fn settings(&self) -> Result<Settings> {
        Settings::read(&self.managed(), &self.home.join(".local/share/hgl-v3"))
    }

    async fn size(&self, unit: &str) -> Result<Size> {
        let (_held, js) = (self.connect)().await?;
        let stream = js.get_stream(format!("KV_{}", bucket(unit))).await?;
        let state = &stream.cached_info().state;
        Ok(Size {
            keys: state.subjects_count,
            messages: state.messages,
            bytes: state.bytes,
        })
    }

    async fn sweep(&self, unit: &str, how: Sweep, from: Option<Resume>) -> Result<Page<Resume>> {
        let (_held, js) = (self.connect)().await?;
        let swept = BucketMaintenance::sweep(&js, unit, how, from, self.clock).await?;
        Ok(swept.into())
    }

    async fn reclaim(&self, pass: &mut Pass<'_>, records: usize) -> Result<u64> {
        let (_held, js) = (self.connect)().await?;
        pass.page(&js, records.try_into()?).await
    }

    fn keep(&self, record: &Record) -> Result<()> {
        let text = serde_json::to_string(record)?;
        self.managed().replace(&self.home.join(RECORD), &text)
    }

    fn say(&self, line: &str) {
        println!("{line}");
    }

    fn replaced(&self) -> bool {
        let program = self.program.as_ref();
        program.is_some_and(|(path, was)| identity(path) != Some(*was))
    }
}

/// What the service kept, if it can be read.
fn kept(managed: &Managed, home: &Path) -> Result<Option<Record>> {
    let text = managed.read(&home.join(RECORD))?;
    Ok(text.as_deref().map(serde_json::from_str).transpose()?)
}

fn units(layout: &Layout) -> Vec<&str> {
    plan::with_buckets(layout).map(String::as_str).collect()
}

/// Whether this is the fixture's program, to which each marker is old enough: no test can
/// wait for that.
fn of_the_fixture() -> bool {
    #[cfg(test)]
    return false;
    #[cfg(not(test))]
    crate::FIXTURE_KEPT_KEYS
}

/// The service itself.
pub async fn run(home: &Path) -> Result<()> {
    let (_, profile) = plan::profile(home)?;
    let layout = crate::hub::contracts()?;
    let connect = async || {
        let held = maintenance::shared(home)?;
        Ok((held, plan::admin(&profile).await?))
    };
    let ahead = ScriptedClock::new(UtcClock.now() + 2 * DAY);
    let clock: &dyn Clock = if of_the_fixture() { &ahead } else { &UtcClock };
    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let stop = Box::pin(async move {
        tokio::select! {
            _ = term.recv() => {}
            _ = interrupt.recv() => {}
        }
    });
    let hub = Installed::new(home, connect, clock);
    let record = kept(&hub.managed(), home).ok().flatten();
    let record = record.unwrap_or_default();
    Service::new(hub, clock, stop, &units(&layout), record)?
        .run()
        .await
}

/// A stream that keeps a bucket from being replaced, swept or passed over.
#[derive(Debug, PartialEq)]
struct Lock {
    name: String,
    /// What takes no record of a unit, and says who made it.
    subject: String,
    since: Time,
}

impl Lock {
    /// Whose it is, by the words of the kit (kit/README.md, "Kit documents").
    fn held(&self) -> String {
        let (whose, so) = match self.subject.strip_prefix("_maintenance.") {
            Some(id) if id.starts_with("guard.") => (
                "a sweep that was interrupted as it released the lock".to_owned(),
                "sweeps go on, a replacement and the two passes wait until it is recovered",
            ),
            Some(id) if id.starts_with("sweep.") => (
                format!("the sweep {}", &id["sweep.".len()..]),
                "a later sweep takes it over, a replacement and the two passes wait",
            ),
            other => (
                format!(
                    "holder {}, a replacement, a restore or an interrupted pass",
                    other.unwrap_or(&self.subject)
                ),
                "it holds the sweep up",
            ),
        };
        let since = utc_stamp(self.since);
        format!("{} is held since {since} by {whose}: {so}", self.name)
    }
}

type Locks = BTreeMap<String, Vec<Lock>>;

/// The locks that are there now. Doctor has the hub's directory, so the service is in no call
/// and none is of its work.
async fn locks(js: &Context, units: &[&str]) -> Result<Locks> {
    let mut out = Locks::new();
    for unit in units {
        let lock = format!("MAINT_{}", bucket(unit));
        for name in [lock.clone(), format!("{lock}=guard")] {
            let stream = match js.get_stream(&name).await {
                Ok(stream) => stream,
                Err(e)
                    if matches!(e.kind(), GetStreamErrorKind::JetStream(e)
                        if e.error_code() == ErrorCode::STREAM_NOT_FOUND) =>
                {
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            let info = stream.cached_info();
            let nanos = info.created.unix_timestamp_nanos().try_into()?;
            out.entry(unit.to_string()).or_default().push(Lock {
                name,
                subject: info.config.subjects.join(", "),
                since: Time::from_timestamp_nanos(nanos),
            });
        }
    }
    Ok(out)
}

/// Doctor's rows on the hub's host. `js` is the administrator's, if the hub answers.
pub async fn checks(host: &Host, js: Option<&Context>) -> Vec<Check> {
    let mut out = vec![];
    if components::stopped(&components::read(host, &[ROLE]), ROLE) {
        out.push(Check::warn(
            "sweep service",
            "stopped, so deletion markers stay in each bucket",
            format!(
                "after a restore: systemctl --user enable --now {SERVICE}. Where it was never set \
                 up: install apply"
            ),
        ));
    }
    let read = async {
        let layout = crate::hub::contracts()?;
        let units = units(&layout);
        let settings = Settings::read(&host.managed, &host.base)?;
        let record = kept(&host.managed, &host.home)?;
        let locks = match js {
            Some(js) => Some(locks(js, &units).await.context("reading the locks")?),
            None => None,
        };
        let now = UtcClock.now();
        anyhow::Ok(rows(
            &settings,
            &units,
            record.as_ref(),
            locks.as_ref(),
            now,
        ))
    };
    let read = read.await.context("what the sweep did is not known");
    out.extend(read.unwrap_or_else(|e| vec![Check::warn("sweep", format!("{e:#}"), LOG)]));
    out
}

const LOG: &str = "read .local/state/hgl-v3/logs/sweep.log";

/// Without `locks` the hub does not answer, and what stopped the last turn is said instead.
fn rows(
    settings: &Settings,
    units: &[&str],
    record: Option<&Record>,
    locks: Option<&Locks>,
    now: Time,
) -> Vec<Check> {
    let (mut fine, mut out) = (vec![], vec![]);
    if record.is_none() {
        out.push(Check::warn(
            "sweep",
            "it has not begun here",
            "the service needs install apply, and the program install staged",
        ));
    }
    for unit in units {
        let name = format!("sweep {unit}");
        let held = locks.and_then(|locks| locks.get(*unit));
        let held = held.map(|held| {
            let held: Vec<_> = held.iter().map(Lock::held).collect();
            held.join(". ")
        });
        let (when, late, trouble) = if settings.leave_out.contains(*unit) {
            ("left out (leave_out of [sweep])".into(), false, None)
        } else {
            match record.and_then(|record| record.buckets.get(*unit)) {
                Some(bucket) => {
                    let when = match bucket.swept {
                        Some(at) => format!("last gone over {}", utc_stamp(at)),
                        None => format!("not gone over since {}", utc_stamp(bucket.since)),
                    };
                    let age = (now - bucket.swept.unwrap_or(bucket.since)).to_std();
                    let late = age.is_ok_and(|age| age > DAY);
                    (when, late, bucket.trouble.as_ref())
                }
                // The service puts each on record as it starts, and at each bucket.
                None => ("not on the service's record".into(), record.is_some(), None),
            }
        };
        let trouble = trouble.filter(|_| late || locks.is_none());
        if let Some(held) = held {
            let late = if late { ", over a day ago" } else { "" };
            out.push(Check::warn(
                name,
                format!("{when}{late}. {held}"),
                "see Document maintenance in the README of install",
            ));
        } else if let Some(why) = trouble {
            out.push(Check::warn(name, format!("{when}: {why}"), LOG));
        } else if late {
            out.push(Check::warn(name, when, LOG));
        } else if record.is_some() {
            fine.push(format!("{unit} {when}"));
        }
    }
    if !fine.is_empty() {
        out.insert(0, Check::ok("sweep", fine.join(", ")));
    }
    out
}

#[cfg(test)]
mod tests;

crate::integration_items!("src_sweep.rs");
