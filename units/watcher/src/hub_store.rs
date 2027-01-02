//! How full the hub's file store and its memory store are, and when they will be full
//! (hgl-ai#8402). A full store refuses every write, so every unit stops at once.
//!
//! The figures are the hub's own, of `/jsz` on its monitor port. The port is on the hub's
//! host, where the watcher runs, and needs no key and no right on the hub. Install writes its
//! address there as `[hub_store] monitor` of the host file.

use std::fmt::Write as _;
use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::disk::human_bytes;
use crate::stall::{Stall, limit_named};

/// How long the port may take to answer.
/// setting: rights: input or resource ceiling
const WAIT: Duration = Duration::from_secs(5);
/// The largest answer that is read. Each stream takes about a kilobyte of it.
/// setting: rights: input or resource ceiling
const MOST: u64 = 16 << 20;
/// Totals, limits and each stream's size, in one answer.
const PATH: &str = "/jsz?streams=true&config=true";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Store {
    File,
    Memory,
}

impl Store {
    pub const ALL: [Self; 2] = [Self::File, Self::Memory];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Memory => "memory",
        }
    }
}

/// One store as the hub states it now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Usage {
    pub used: u64,
    pub limit: u64,
    /// Its streams, largest first. A bucket `doc.x` is the stream `KV_doc_x`.
    pub streams: Vec<(String, u64)>,
}

/// Both stores. One without a limit cannot be measured against it, and is none.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reading {
    pub file: Option<Usage>,
    pub memory: Option<Usage>,
}

impl Reading {
    /// From the body of `/jsz`.
    pub fn parse(body: &[u8]) -> Result<Self> {
        let jsz: Value = serde_json::from_slice(body).context("the hub's /jsz is not JSON")?;
        let usage = |used: &str, limit: &str, storage: &str| -> Result<Option<Usage>> {
            let used = jsz[used]
                .as_u64()
                .with_context(|| format!("the hub does not state its {storage} store"))?;
            let Some(limit) = jsz["config"][limit].as_u64().filter(|n| *n > 0) else {
                return Ok(None);
            };
            let accounts = jsz["account_details"].as_array().into_iter().flatten();
            let mut streams: Vec<(String, u64)> = accounts
                .filter_map(|a| a["stream_detail"].as_array())
                .flatten()
                .filter(|s| s["config"]["storage"] == storage)
                .filter_map(|s| Some((s["name"].as_str()?.into(), s["state"]["bytes"].as_u64()?)))
                .collect();
            streams.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            Ok(Some(Usage {
                used,
                limit,
                streams,
            }))
        };
        let reading = Self {
            file: usage("storage", "max_storage", "file")?,
            memory: usage("memory", "max_memory", "memory")?,
        };
        ensure!(
            reading.file.is_some() || reading.memory.is_some(),
            "the hub states no limit of its stores"
        );
        Ok(reading)
    }

    pub fn of(&self, store: Store) -> Option<&Usage> {
        match store {
            Store::File => self.file.as_ref(),
            Store::Memory => self.memory.as_ref(),
        }
    }
}

/// Where the figures come from.
#[async_trait::async_trait]
pub trait Port: Send + Sync {
    /// The body of `/jsz`, with the streams and the configuration.
    async fn jsz(&self) -> Result<Vec<u8>>;
}

/// The monitor port of the hub that runs here.
pub struct Monitor(pub SocketAddr);

#[async_trait::async_trait]
impl Port for Monitor {
    async fn jsz(&self) -> Result<Vec<u8>> {
        tokio::time::timeout(WAIT, fetch(self.0))
            .await
            .with_context(|| format!("the hub's monitor port gave no answer in {WAIT:?}"))?
    }
}

async fn fetch(monitor: SocketAddr) -> Result<Vec<u8>> {
    let connected = TcpStream::connect(monitor).await;
    let mut socket = connected.context("the hub's monitor port cannot be reached")?;
    // To a request of HTTP/1.0 the body comes whole, and ends with the connection.
    let request = format!("GET {PATH} HTTP/1.0\r\nHost: {monitor}\r\n\r\n");
    socket.write_all(request.as_bytes()).await?;
    let mut answer = Vec::new();
    socket.take(MOST + 1).read_to_end(&mut answer).await?;
    ensure!(
        answer.len() as u64 <= MOST,
        "the hub's /jsz is over {MOST} bytes"
    );
    body(&answer).map(Into::into)
}

/// The body of a 200. One that was cut short is refused later, as it is no JSON.
fn body(answer: &[u8]) -> Result<&[u8]> {
    const END: &[u8] = b"\r\n\r\n";
    let end = answer.windows(END.len()).position(|w| w == END);
    let end = end.context("the hub's monitor port does not speak HTTP")?;
    let head = String::from_utf8_lossy(&answer[..end]);
    let mut words = head.split_ascii_whitespace();
    let http = words.next().is_some_and(|w| w.starts_with("HTTP/1."));
    ensure!(
        http && words.next() == Some("200"),
        "the hub's monitor port gave no 200"
    );
    Ok(&answer[end + END.len()..])
}

/// Why there is no port to read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Absent {
    /// The host file names none, as on each host that is not the hub's.
    Unnamed,
    /// A command that runs through a turn's relay reaches the hub alone.
    Relayed,
}

impl Absent {
    pub fn why(self) -> &'static str {
        match self {
            Self::Unnamed => "the host file has no [hub_store] monitor",
            Self::Relayed => "the hub's monitor port is unavailable through the relay",
        }
    }

    pub fn fix(self) -> &'static str {
        match self {
            Self::Unnamed => "run the watcher on the hub's host, where install writes it",
            Self::Relayed => "run it on the hub's host with --host-file",
        }
    }
}

/// The port, or why there is none.
pub type Source<'a> = std::result::Result<&'a dyn Port, Absent>;

/// What one look at the hub gave.
#[derive(Debug)]
pub enum Look {
    Off(Absent),
    Failed(String),
    Read(Reading),
}

impl Default for Look {
    fn default() -> Self {
        Self::Off(Absent::Unnamed)
    }
}

impl Look {
    pub async fn take(source: Source<'_>) -> Self {
        let port = match source {
            Ok(port) => port,
            Err(absent) => return Self::Off(absent),
        };
        match port.jsz().await.and_then(|body| Reading::parse(&body)) {
            Ok(reading) => Self::Read(reading),
            Err(e) => Self::Failed(format!("{e:#}")),
        }
    }

    /// The incidents that this look neither raises nor ends. Without figures that is each one.
    /// Without a growth it is the urgent one, where the time left is judged at all.
    pub fn undecided(&self, samples: &Samples, limits: &Limits, now: DateTime<Utc>) -> Vec<String> {
        let mut keys = Vec::new();
        for store in Store::ALL {
            let usage = match self {
                Self::Read(reading) => match reading.of(store) {
                    Some(usage) => usage,
                    // A store without a limit is not judged, so nothing holds of it.
                    None => continue,
                },
                Self::Off(_) | Self::Failed(_) => {
                    keys.extend([Level::High, Level::Critical].map(|level| key(store, level)));
                    continue;
                }
            };
            let growth = samples.growth(store, usage.used, now, limits.growth_over);
            if growth.is_none() && !limits.full_within.is_zero() {
                keys.push(key(store, Level::Critical));
            }
        }
        keys
    }
}

/// When to raise an alarm: `hub_store_*` of `stall_limits`. The defaults are those of the
/// contract, and hold where a row is absent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// The share, in percent, from which there is the first alarm.
    pub high_percent: u64,
    /// The share from which there is the urgent one.
    pub critical_percent: u64,
    /// The urgent one comes too where the store is full in less than this. Zero: it does not.
    pub full_within: TimeDelta,
    /// Growth is measured over this time.
    pub growth_over: TimeDelta,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            high_percent: 70,
            critical_percent: 90,
            full_within: TimeDelta::hours(6),
            growth_over: TimeDelta::minutes(30),
        }
    }
}

impl Limits {
    /// The rows that are there, and the default for each other one. Shares in another order
    /// than first and second are both the defaults (`contracts/README.md`).
    pub fn of(
        high: Option<u64>,
        critical: Option<u64>,
        full_within: Option<TimeDelta>,
        growth_over: Option<TimeDelta>,
    ) -> Self {
        let own = Self::default();
        let high_percent = high.unwrap_or(own.high_percent);
        let critical_percent = critical.unwrap_or(own.critical_percent);
        let limits = Self {
            full_within: full_within.unwrap_or(own.full_within),
            growth_over: growth_over.unwrap_or(own.growth_over),
            ..own
        };
        if high_percent >= critical_percent {
            return limits;
        }
        Self {
            high_percent,
            critical_percent,
            ..limits
        }
    }
}

/// What was in use at one look.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Sample {
    /// Seconds since 1970, UTC.
    at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    file: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    memory: Option<u64>,
}

impl Sample {
    fn of(&self, store: Store) -> Option<u64> {
        match store {
            Store::File => self.file,
            Store::Memory => self.memory,
        }
    }
}

/// The looks that growth is measured from, oldest first. The ledger keeps them, so that a
/// short restart does not begin again and `watcher check` has them too.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Samples(Vec<Sample>);

impl Samples {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Add `reading`, and drop what no later look needs: all before the newest sample that is
    /// at least `over` old. A sample from after `now` is of a clock that was set back.
    pub fn add(&mut self, reading: &Reading, now: DateTime<Utc>, over: TimeDelta) {
        let now = now.timestamp();
        self.0.retain(|s| s.at < now);
        let base = self.0.iter().rposition(|s| old_enough(s, now, over));
        self.0.drain(..base.unwrap_or(0));
        self.0.push(Sample {
            at: now,
            file: reading.file.as_ref().map(|u| u.used),
            memory: reading.memory.as_ref().map(|u| u.used),
        });
    }

    /// The growth of `store` since the newest sample that is at least `over` old. None before
    /// there is one, as a burst is no trend. None too where that one is twice as old: nobody
    /// looked for so long that it says nothing of the last `over`.
    fn growth(
        &self,
        store: Store,
        used: u64,
        now: DateTime<Utc>,
        over: TimeDelta,
    ) -> Option<Growth> {
        let now = now.timestamp();
        let base = self.0.iter().rev().find(|s| old_enough(s, now, over))?;
        let secs = now - base.at;
        (secs <= over.num_seconds().max(1).saturating_mul(2)).then_some(())?;
        Some(Growth {
            bytes: i128::from(used) - i128::from(base.of(store)?),
            secs: secs.into(),
        })
    }
}

fn old_enough(sample: &Sample, now: i64, over: TimeDelta) -> bool {
    now - sample.at >= over.num_seconds().max(1)
}

/// So many bytes in so many seconds, which are more than none. It is never rounded before
/// the time left is judged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Growth {
    bytes: i128,
    secs: i128,
}

impl Growth {
    /// Bytes in an hour, rounded up: a store that grows has at least 1.
    fn per_hour(self) -> i64 {
        let bytes = self.bytes * 3600;
        let up = bytes / self.secs + i128::from(bytes > 0 && bytes % self.secs != 0);
        i64::try_from(up).unwrap_or(if up < 0 { i64::MIN } else { i64::MAX })
    }

    /// Whole hours until `free` bytes are used, where the store grows.
    fn hours_left(self, free: u64) -> Option<u64> {
        let hours = i128::from(free) * self.secs / (self.bytes > 0).then_some(self.bytes * 3600)?;
        Some(u64::try_from(hours).unwrap_or(u64::MAX))
    }

    fn fills(self, free: u64, within: TimeDelta) -> bool {
        self.bytes > 0
            && i128::from(free) * self.secs < i128::from(within.num_seconds()) * self.bytes
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    /// Past the first share.
    High,
    /// Past the second share, or full soon.
    Critical,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::High => "high",
            Self::Critical => "critical",
        }
    }
}

/// The incident. The two levels are two incidents: the first alarm stays one alarm while the
/// urgent one comes and ends.
fn key(store: Store, level: Level) -> String {
    format!("hub-store:{}:{}", store.as_str(), level.as_str())
}

/// One alarm that holds now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Alarm {
    store: Store,
    level: Level,
    /// The row of `stall_limits` that was passed.
    row: &'static str,
    used: u64,
    limit: u64,
    /// Bytes in an hour, once it can be measured.
    growth: Option<i64>,
    /// Whole hours until the store is full, where it grows.
    hours_left: Option<u64>,
    /// The three largest streams.
    largest: Vec<(String, u64)>,
}

impl Alarm {
    pub fn key(&self) -> String {
        key(self.store, self.level)
    }

    /// The stall, for a store that was first seen at this level at `since`.
    pub fn to_stall(&self, since: &str) -> Stall {
        let largest = self.largest.iter();
        let largest: Vec<Value> = largest
            .map(|(stream, bytes)| json!({"stream": stream, "bytes": bytes}))
            .collect();
        let mut body = json!({
            "kind": "hub_store", "store": self.store.as_str(), "level": self.level.as_str(),
            "used_bytes": self.used, "limit_bytes": self.limit, "since": since,
            "largest": largest, "limit": limit_named(self.row),
        });
        if let Some(growth) = self.growth {
            body["growth_bytes_per_hour"] = growth.into();
        }
        if let Some(hours) = self.hours_left {
            body["hours_left"] = hours.into();
        }
        Stall::simple(self.key(), None, body, self.summary())
    }

    /// The line of `watcher check`.
    fn summary(&self) -> String {
        let mut line = format!(
            "the hub's {} store is {}: {}",
            self.store.as_str(),
            self.level.as_str(),
            share(self.used, self.limit),
        );
        match self.growth {
            Some(growth) => {
                let sign = if growth < 0 { "-" } else { "+" };
                let size = human_bytes(growth.unsigned_abs());
                write!(line, ", {sign}{size} an hour")
            }
            None => write!(line, ", growth not measured yet"),
        }
        .expect("string write");
        match self.hours_left {
            Some(0) => line += ", less than 1h left",
            Some(hours) => write!(line, ", {hours}h left").expect("string write"),
            None => {}
        }
        if !self.largest.is_empty() {
            let rows = self.largest.iter();
            let rows: Vec<String> = rows
                .map(|(name, size)| format!("{name} {}", human_bytes(*size)))
                .collect();
            write!(line, "; largest: {}", rows.join(", ")).expect("string write");
        }
        line
    }
}

/// Such as `87% of 68.7 GB used`. Rounded down, so it never shows a share that is not reached.
fn share(used: u64, limit: u64) -> String {
    let percent = u128::from(used) * 100 / u128::from(limit.max(1));
    format!("{percent}% of {} used", human_bytes(limit))
}

impl std::fmt::Display for Reading {
    /// Both stores in one line, for health.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (n, store) in Store::ALL.into_iter().enumerate() {
            let sep = if n == 0 { "" } else { ", " };
            write!(f, "{sep}{} ", store.as_str())?;
            match self.of(store) {
                Some(usage) => f.write_str(&share(usage.used, usage.limit))?,
                None => f.write_str("has no limit")?,
            }
        }
        Ok(())
    }
}

/// Every alarm that holds at `now`.
pub fn evaluate(
    reading: &Reading,
    samples: &Samples,
    limits: &Limits,
    now: DateTime<Utc>,
) -> Vec<Alarm> {
    let mut alarms = Vec::new();
    for store in Store::ALL {
        let Some(usage) = reading.of(store) else {
            continue;
        };
        let growth = samples.growth(store, usage.used, now, limits.growth_over);
        let free = usage.limit.saturating_sub(usage.used);
        let from = |percent: u64| {
            u128::from(usage.used) * 100 >= u128::from(percent) * u128::from(usage.limit)
        };
        let high = from(limits.high_percent).then_some("hub_store_percent");
        let critical = if from(limits.critical_percent) {
            Some("hub_store_critical_percent")
        } else {
            let soon = growth.is_some_and(|g| g.fills(free, limits.full_within));
            soon.then_some("hub_store_full_within")
        };
        for (level, row) in [(Level::High, high), (Level::Critical, critical)] {
            let Some(row) = row else { continue };
            alarms.push(Alarm {
                store,
                level,
                row,
                used: usage.used,
                limit: usage.limit,
                growth: growth.map(Growth::per_hour),
                hours_left: growth.and_then(|g| g.hours_left(free)),
                largest: usage.streams.iter().take(3).cloned().collect(),
            });
        }
    }
    alarms
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::tests::{active, published};
    use crate::{Placements, command, schema, service};
    use hgl_ai_kit::clock::{ScriptedClock, utc_stamp};
    use hgl_ai_kit::hub::memory::{MemoryClient, MemoryHub};
    use hgl_ai_kit::{Answer, Clock, Draft, Hub, Running};

    const G: u64 = 1_000_000_000;
    const HIGH: &str = "hub-store:file:high";
    const CRITICAL: &str = "hub-store:file:critical";

    /// The hub's answer with a file store of 100 GB and a memory store of 4 GB.
    fn jsz(file: u64, memory: u64) -> Value {
        let stream = |name: &str, storage: &str, bytes: u64| json!({"name": name, "config": {"storage": storage}, "state": {"bytes": bytes}});
        json!({
            "storage": file, "memory": memory,
            "config": {"max_storage": 100 * G, "max_memory": 4 * G},
            "account_details": [
                {"name": "EMPTY"},
                {"name": "HUB", "stream_detail": [
                    stream("EVT", "file", 3 * G), stream("KV_doc_state", "file", 40 * G),
                    stream("REPLY", "memory", memory), stream("KV_doc_forge", "file", 2 * G),
                    stream("REQ", "file", G)
                ]}
            ]
        })
    }

    fn reading(file: u64, memory: u64) -> Reading {
        Reading::parse(jsz(file, memory).to_string().as_bytes()).unwrap()
    }

    /// A monitor port that answers with the use of the file store, or not at all.
    #[derive(Default)]
    struct Played(Mutex<Option<u64>>);

    #[async_trait::async_trait]
    impl Port for Played {
        async fn jsz(&self) -> Result<Vec<u8>> {
            let used = self.0.lock().unwrap().context("no answer")?;
            Ok(jsz(used, 0).to_string().into_bytes())
        }
    }

    /// The service on a hub of virtual time, with a tick each five minutes.
    struct Farm {
        mem: MemoryHub,
        clock: ScriptedClock,
        watcher: Arc<MemoryClient>,
        port: Arc<Played>,
        running: Running,
        ticks: u64,
    }

    impl Farm {
        async fn start() -> Self {
            let (mem, clock) = MemoryHub::scripted();
            let rules = mem.connect("rules");
            rules
                .doc_create("doc.rules.rules", json!({}))
                .await
                .unwrap();
            let watcher = Arc::new(mem.connect("watcher"));
            let port = Arc::new(Played::default());
            let running = Self::serve(&watcher, &port).await;
            Self {
                mem,
                clock,
                watcher,
                port,
                running,
                ticks: 0,
            }
        }

        async fn serve(watcher: &Arc<MemoryClient>, port: &Arc<Played>) -> Running {
            let store = Some(port.clone() as Arc<dyn Port>);
            service::start_with(watcher.clone(), Placements::new(), store)
                .await
                .unwrap()
        }

        /// A tick at which the file store holds `used`, or the port does not answer.
        async fn tick(&mut self, used: Option<u64>) {
            *self.port.0.lock().unwrap() = used;
            self.clock.advance(TimeDelta::minutes(5));
            self.ticks += 1;
            let (id, now) = (format!("tick-{}", self.ticks), self.clock.now());
            let body = json!({
                "schedule": "watch", "seq": self.ticks, "due": utc_stamp(now),
                "not_after": utc_stamp(now + TimeDelta::minutes(5)),
            });
            let draft = Draft::new("evt.scheduler.tick", body).id(&id);
            let scheduler = self.mem.connect("scheduler");
            scheduler.publish(draft).await.unwrap();
            self.running
                .wait(|s| s.handled.iter().any(|(_, done, _)| *done == id))
                .await;
        }

        async fn ticks(&mut self, n: u32, used: u64) {
            for _ in 0..n {
                self.tick(Some(used)).await;
            }
        }

        /// The level and the passed row of each event so far.
        fn events(&self) -> Vec<(String, String)> {
            let text = |v: &Value| v.as_str().unwrap().to_owned();
            published(&self.mem)
                .iter()
                .inspect(|(_, body)| assert!(schema::accepts("evt.watcher.stall.v10", body)))
                .map(|(_, body)| (text(&body["level"]), text(&body["limit"]["name"])))
                .collect()
        }
    }

    fn event(level: &str, row: &str) -> (String, String) {
        (level.into(), row.into())
    }

    #[tokio::test]
    async fn a_steady_store_gives_nothing_below_the_share_and_one_alarm_above_it() {
        let mut farm = Farm::start().await;
        farm.ticks(8, 70 * G - 1).await;
        assert_eq!(farm.events(), []);
        // The step over the share is a growth of a byte. A restart repeats nothing.
        farm.ticks(8, 70 * G).await;
        farm.running.stop().await.unwrap();
        farm.running = Farm::serve(&farm.watcher, &farm.port).await;
        farm.ticks(8, 71 * G).await;
        let high = || event("high", "hub_store_percent");
        assert_eq!(farm.events(), [high()]);
        // It ends below the share, and a new crossing is a new event.
        farm.ticks(1, 70 * G - 1).await;
        assert_eq!(active(&farm.mem), [""; 0]);
        farm.ticks(1, 70 * G).await;
        assert_eq!(farm.events(), [high(), high()]);
        farm.running.stop().await.unwrap();
    }

    #[tokio::test]
    async fn fast_growth_is_urgent_below_the_first_share_and_ends_when_it_stops() {
        let mut farm = Farm::start().await;
        // 12 GB an hour: at 30 GB and more there are less than six hours left.
        let mut used = 30 * G;
        for _ in 0..6 {
            farm.tick(Some(used)).await;
            used += G;
        }
        assert_eq!(farm.events(), [], "no trend in less than 30 minutes");
        for _ in 0..3 {
            farm.tick(Some(used)).await;
            used += G;
        }
        assert_eq!(farm.events(), [event("critical", "hub_store_full_within")]);
        let body = &published(&farm.mem)[0].1;
        assert_eq!(body["growth_bytes_per_hour"], 12 * G);
        assert_eq!(body["hours_left"], 5);
        assert_eq!(body["used_bytes"], 36 * G);
        assert_eq!(active(&farm.mem), [CRITICAL]);
        farm.ticks(7, used).await;
        assert_eq!(active(&farm.mem), [""; 0]);
        assert_eq!(farm.events().len(), 1);
        farm.running.stop().await.unwrap();
    }

    #[tokio::test]
    async fn figures_that_cannot_be_read_or_measured_end_no_alarm() {
        let mut farm = Farm::start().await;
        farm.ticks(1, 95 * G).await;
        assert_eq!(active(&farm.mem), [CRITICAL, HIGH]);
        farm.tick(None).await;
        assert_eq!(active(&farm.mem), [CRITICAL, HIGH]);

        // The check names what it could not read, and so does health.
        let port: Source = Ok(farm.port.as_ref());
        let none = Placements::new();
        let check = command::run_check_with(farm.watcher.as_ref(), &none, port).await;
        let error = format!("{:#}", check.unwrap_err());
        assert!(error.contains("the hub's store: no answer"), "{error}");
        let health = service::health_checks_with(farm.watcher.as_ref(), Some(&none), port).await;
        let row = health.iter().find(|c| c.name == "hub-store").unwrap();
        assert_eq!(row.level, hgl_ai_kit::Level::Warn);

        // Below both shares the first alarm is over. The time left is not known, so the urgent
        // one stays until it is.
        farm.ticks(4, 50 * G).await;
        assert_eq!(active(&farm.mem), [CRITICAL]);
        farm.ticks(1, 50 * G).await;
        assert_eq!(active(&farm.mem), [""; 0]);
        assert_eq!(farm.events().len(), 2);
        farm.running.stop().await.unwrap();
    }

    #[tokio::test]
    async fn a_check_without_a_monitor_port_says_so_and_passes() {
        let farm = Farm::start().await;
        let done = command::run_check(farm.watcher.as_ref()).await.unwrap();
        assert!(
            done.text.contains("no [hub_store] monitor"),
            "{}",
            done.text
        );
        assert_eq!(done.value, json!([]));
        // Through a relay the host file is not the reason.
        let (hub, none) = (farm.watcher.as_ref(), Placements::new());
        let relayed = command::run_check_with(hub, &none, Err(Absent::Relayed)).await;
        let text = relayed.unwrap().text;
        assert!(
            text.contains("through the relay") && !text.contains("host file"),
            "{text}"
        );
        let health = service::health_checks_with(hub, None, Err(Absent::Relayed)).await;
        let row = health.iter().find(|c| c.name == "hub-store").unwrap();
        assert!(row.line().contains("through the relay"), "{}", row.line());
        farm.running.stop().await.unwrap();
    }

    /// The service reads the port for each answer: before its first tick too, and not as the
    /// last tick saw it.
    #[tokio::test]
    async fn the_running_service_reads_the_port_for_its_health() {
        let farm = Farm::start().await;
        farm.mem.only("req.watcher.health", &["operator"]);
        let operator = farm.mem.connect("operator");
        for (used, want) in [
            (Some(61 * G), "file 61% of 100.0 GB used"),
            (Some(62 * G), "file 62% of 100.0 GB used"),
            (None, "no answer"),
        ] {
            *farm.port.0.lock().unwrap() = used;
            let until = farm.clock.now() + TimeDelta::minutes(1);
            let ask = Draft::new("req.watcher.health", json!({}));
            let Answer::Reply(reply) = operator.request(ask, until).await.unwrap() else {
                panic!("no health reply");
            };
            let text = reply.body.to_string();
            assert!(text.contains(want), "{text}");
        }
        farm.running.stop().await.unwrap();
    }

    fn at(minutes: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000 + minutes * 60, 0).unwrap()
    }

    /// The samples of looks at `(minute, use of the file store)`.
    fn samples(looks: &[(i64, u64)]) -> Samples {
        let mut samples = Samples::default();
        for (minute, used) in looks {
            samples.add(&reading(*used, 0), at(*minute), TimeDelta::minutes(30));
        }
        samples
    }

    fn growth(samples: &Samples, minute: i64, used: u64) -> Option<i64> {
        let growth = samples.growth(Store::File, used, at(minute), TimeDelta::minutes(30));
        growth.map(Growth::per_hour)
    }

    #[test]
    fn samples_stay_few_and_growth_needs_one_of_the_last_half_hour_to_hour() {
        let looks: Vec<(i64, u64)> = (0..50).map(|n| (n * 5, G)).collect();
        let mut kept = samples(&looks);
        assert_eq!(kept.0.len(), 7);
        let text = serde_json::to_value(&kept).unwrap();
        assert_eq!(serde_json::from_value::<Samples>(text).unwrap(), kept);
        // A clock that was set back measures nothing.
        kept.add(&reading(G, 0), at(-60), TimeDelta::minutes(30));
        assert_eq!(kept.0.len(), 1);

        let one = samples(&[(0, G)]);
        assert_eq!(growth(&one, 29, 2 * G), None);
        assert_eq!(growth(&one, 30, 2 * G), Some(2 * G as i64));
        assert_eq!(growth(&one, 60, 2 * G), Some(G as i64));
        assert_eq!(growth(&one, 61, 2 * G), None, "nobody looked for an hour");
    }

    #[test]
    fn growth_is_rounded_up_only_after_the_time_left_is_judged() {
        let hour = |bytes: i128| Growth { bytes, secs: 7200 };
        assert_eq!(hour(1).per_hour(), 1);
        assert_eq!(hour(3).per_hour(), 2);
        assert_eq!(hour(-3).per_hour(), -1);
        assert_eq!(hour(0).per_hour(), 0);
        // Half a byte an hour and one byte free are two hours, not one.
        assert_eq!(hour(1).hours_left(1), Some(2));
        assert!(!hour(1).fills(1, TimeDelta::hours(2)));
        assert!(hour(1).fills(1, TimeDelta::hours(3)));
        assert!(!hour(1).fills(0, TimeDelta::zero()), "zero judges no time");
        for still in [0, -1] {
            assert_eq!(hour(still).hours_left(1), None);
            assert!(!hour(still).fills(0, TimeDelta::hours(6)));
        }
    }

    #[test]
    fn a_stall_has_the_limit_the_use_the_growth_the_hours_and_the_three_largest() {
        let now = at(60);
        let mut samples = Samples::default();
        samples.add(&reading(89 * G, 3 * G), at(0), TimeDelta::minutes(30));
        let alarms = evaluate(&reading(91 * G, 3 * G), &samples, &Limits::default(), now);
        let stalls: Vec<Stall> = alarms.iter().map(|a| a.to_stall(&utc_stamp(now))).collect();
        let keys: Vec<&str> = stalls.iter().map(|s| s.key.as_str()).collect();
        assert_eq!(keys, [HIGH, CRITICAL, "hub-store:memory:high"]);
        for stall in &stalls {
            assert!(
                schema::accepts("evt.watcher.stall.v10", &stall.body),
                "{}",
                stall.body
            );
        }
        // Both rows of the urgent one are passed: the share is named.
        assert_eq!(
            stalls[1].body,
            json!({
                "key": CRITICAL,
                "kind": "hub_store", "store": "file", "level": "critical",
                "used_bytes": 91 * G, "limit_bytes": 100 * G, "since": utc_stamp(now),
                "growth_bytes_per_hour": 2 * G, "hours_left": 4,
                "largest": [
                    {"stream": "KV_doc_state", "bytes": 40 * G},
                    {"stream": "EVT", "bytes": 3 * G},
                    {"stream": "KV_doc_forge", "bytes": 2 * G},
                ],
                "limit": {"name": "hub_store_critical_percent"},
            })
        );
        assert_eq!(
            stalls[1].summary,
            "the hub's file store is critical: 91% of 100.0 GB used, +2.0 GB an hour, 4h left; \
             largest: KV_doc_state 40.0 GB, EVT 3.0 GB, KV_doc_forge 2.0 GB"
        );
        assert!(stalls[2].summary.ends_with("largest: REPLY 3.0 GB"));
    }

    #[test]
    fn the_rules_set_each_limit_and_shares_out_of_order_are_both_the_defaults() {
        let limits = |rows: Value| {
            let rules = json!({ "stall_limits": rows });
            crate::rules::Rules::from_value(&rules)
                .unwrap()
                .limits()
                .hub_store
        };
        let own = Limits::default();
        assert_eq!(limits(json!({})), own);
        let all = limits(json!({
            "hub_store_percent": 50, "hub_store_critical_percent": 60,
            "hub_store_full_within": "0s", "hub_store_growth_over": "1h"
        }));
        let want = Limits {
            high_percent: 50,
            critical_percent: 60,
            full_within: TimeDelta::zero(),
            growth_over: TimeDelta::hours(1),
        };
        assert_eq!(all, want);
        assert_eq!(limits(json!({"hub_store_percent": 90})), own);
    }

    #[test]
    fn a_store_without_a_limit_is_left_out_and_an_answer_without_figures_is_an_error() {
        let mut one = jsz(G, G);
        one["config"]["max_memory"] = json!(0);
        let one = Reading::parse(one.to_string().as_bytes()).unwrap();
        assert!(one.file.is_some() && one.memory.is_none());
        assert_eq!(
            one.to_string(),
            "file 1% of 100.0 GB used, memory has no limit"
        );
        for bad in ["{", "{}", r#"{"storage":1,"memory":1,"config":{}}"#] {
            assert!(Reading::parse(bad.as_bytes()).is_err(), "{bad}");
        }
        assert_eq!(body(b"HTTP/1.0 200 OK\r\nA: b\r\n\r\n{}").unwrap(), b"{}");
        for bad in [
            "HTTP/1.0 404 Not Found\r\n\r\n{}",
            "HTTP/1.0 200 OK",
            "INFO\r\n\r\n",
        ] {
            assert!(body(bad.as_bytes()).is_err(), "{bad}");
        }
    }
}
