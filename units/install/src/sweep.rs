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
use async_nats::jetstream::Context;
use hgl_ai_kit::{
    Check, Clock, Time, UtcClock,
    clock::utc_stamp,
    hub::nats::{
        bucket,
        maintenance::{BucketMaintenance, Busy, Family, Resume, Sweep, Swept},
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
/// Records of one call. At the default rate its purges are those of one second.
const RECORDS: std::ops::RangeInclusive<usize> = 100..=1000;
/// Between two calls at least, so that the services and other commands get their turn.
const GAP: Duration = Duration::from_millis(50);
/// Until the hub's directory is asked for again, which another command has alone.
const AGAIN: Duration = Duration::from_secs(1);
/// Families of keys that the log names, the largest first.
const FAMILIES: usize = 20;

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
            ("purges_a_second", self.purges_a_second, 1..=10_000),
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

    fn records(&self) -> usize {
        (self.purges_a_second as usize).clamp(*RECORDS.start(), *RECORDS.end())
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
    /// When its turn first came.
    since: Time,
    /// When the sweep last came to its end.
    swept: Option<Time>,
    /// What stopped its last turn.
    trouble: Option<Trouble>,
    /// The lock had to stay, so nothing may replace the bucket.
    lock_kept: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Trouble {
    why: String,
    /// Another holder has the bucket's lock.
    held: bool,
}

impl Trouble {
    fn of(e: &anyhow::Error) -> Self {
        Self {
            why: format!("{e:#}"),
            held: e.downcast_ref::<Busy>().is_some(),
        }
    }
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
    /// Markers since the last line of the log on it.
    markers: u64,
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

    /// After a call that began at `from` and did so many purges.
    async fn pace(&mut self, from: Instant, settings: &Settings, purges: u64) -> Result<(), End> {
        let left = settings.time_of(purges).saturating_sub(from.elapsed());
        self.wait(left.max(GAP)).await
    }

    async fn round(&mut self) -> Result<(), End> {
        for i in 0..self.turns.len() {
            // Read at each bucket, so that a change does not wait for a long round.
            let settings = self.hub.settings()?;
            let unit = self.turns[i].unit;
            if settings.leave_out.contains(unit) {
                self.record.buckets.remove(unit);
                continue;
            }
            let now = self.clock.now();
            let bucket = self.record.buckets.entry(unit.to_owned());
            bucket.or_insert(Bucket {
                since: now,
                swept: None,
                trouble: None,
                lock_kept: false,
            });
            let trouble = match self.turn(i, &settings).await {
                Ok(()) => None,
                Err(End::Asked) => return Err(End::Asked),
                // The others go on.
                Err(End::Failed(e)) => Some(Trouble::of(&e)),
            };
            let bucket = self.record.buckets.get_mut(unit).expect("made above");
            let news = trouble
                .clone()
                .filter(|t| bucket.trouble.as_ref() != Some(t));
            bucket.trouble = trouble;
            if let Some(news) = news {
                self.say(&format!("{unit}: passed over: {}", news.why));
            }
            self.keep();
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
            records: settings.records().try_into().expect("at least one"),
        };
        let lock_kept = loop {
            let from = Instant::now();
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
            self.pace(from, settings, page.markers).await?;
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
        bucket.lock_kept = lock_kept;
        self.report(i).await?;
        // They need the lock for themselves, and it is known to stay.
        if !lock_kept {
            self.passes(i, settings).await?;
        }
        Ok(())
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
                let from = Instant::now();
                let pass = &mut self.turns[i].passes[p];
                let purged = match self.hub.reclaim(pass, settings.records()).await {
                    Err(e) if in_use(&e) => {
                        self.wait(AGAIN).await?;
                        continue;
                    }
                    purged => purged?,
                };
                let end = pass.cursor.is_none();
                self.pace(from, settings, purged).await?;
                if end {
                    break;
                }
            }
        }
        Ok(())
    }

    /// The line on a bucket, once the sweep has first come to its end and then once a day.
    async fn report(&mut self, i: usize) -> Result<(), End> {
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
    let more = all.len().saturating_sub(FAMILIES);
    let named = all.iter().take(FAMILIES).map(|(name, f)| {
        let (records, bytes) = (f.records, f.bytes);
        format!("{name} {records} records {bytes} bytes")
    });
    let mut out: Vec<_> = named.collect();
    if more > 0 {
        out.push(format!("{more} families more"));
    }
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

/// The service itself.
pub async fn run(home: &Path) -> Result<()> {
    let (_, profile) = plan::profile(home)?;
    let layout = crate::hub::contracts()?;
    let connect = async || {
        let held = maintenance::shared(home)?;
        Ok((held, plan::admin(&profile).await?))
    };
    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let stop = Box::pin(async move {
        tokio::select! {
            _ = term.recv() => {}
            _ = interrupt.recv() => {}
        }
    });
    let hub = Installed::new(home, connect, &UtcClock);
    let record = kept(&hub.managed(), home).ok().flatten();
    let record = record.unwrap_or_default();
    Service::new(hub, &UtcClock, stop, &units(&layout), record)?
        .run()
        .await
}

/// Doctor's rows on the hub's host.
pub fn checks(host: &Host) -> Vec<Check> {
    let read = || {
        let layout = crate::hub::contracts()?;
        let settings = Settings::read(&host.managed, &host.base)?;
        let record = kept(&host.managed, &host.home)?;
        anyhow::Ok(rows(
            &settings,
            &units(&layout),
            record.as_ref(),
            UtcClock.now(),
        ))
    };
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
    out.extend(
        read()
            .context("what the sweep did is not known")
            .unwrap_or_else(|e| {
                vec![Check::warn(
                    "sweep",
                    format!("{e:#}"),
                    "read .local/state/hgl-v3/logs/sweep.log",
                )]
            }),
    );
    out
}

fn rows(settings: &Settings, units: &[&str], record: Option<&Record>, now: Time) -> Vec<Check> {
    const LOG: &str = "read .local/state/hgl-v3/logs/sweep.log";
    const LOCK: &str = "see Document maintenance in the README of install";
    let Some(record) = record else {
        return vec![Check::warn(
            "sweep",
            "it has not begun here",
            "the service needs install apply, and the program install staged",
        )];
    };
    let (mut fine, mut out) = (vec![], vec![]);
    for unit in units {
        if settings.leave_out.contains(*unit) {
            fine.push(format!("{unit} left out (leave_out of [sweep])"));
            continue;
        }
        let name = format!("sweep {unit}");
        let Some(bucket) = record.buckets.get(*unit) else {
            fine.push(format!("{unit} not begun"));
            continue;
        };
        let when = match bucket.swept {
            Some(at) => format!("last gone over {}", utc_stamp(at)),
            None => format!("not gone over since {}", utc_stamp(bucket.since)),
        };
        let age = (now - bucket.swept.unwrap_or(bucket.since)).to_std();
        let late = age.is_ok_and(|age| age > DAY);
        match &bucket.trouble {
            Some(trouble) if trouble.held => {
                out.push(Check::warn(
                    name,
                    format!("{when}, held up: {}", trouble.why),
                    LOCK,
                ));
            }
            Some(trouble) if late => {
                out.push(Check::warn(name, format!("{when}: {}", trouble.why), LOG));
            }
            _ if late => out.push(Check::warn(name, when, LOG)),
            _ if bucket.lock_kept => out.push(Check::warn(
                name,
                format!(
                    "{when}. An interrupted sweep left the lock MAINT_{}, so nothing may \
                     replace the bucket. Sweeps go on",
                    hgl_ai_kit::hub::nats::bucket(unit)
                ),
                LOCK,
            )),
            _ => fine.push(format!("{unit} {when}")),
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
