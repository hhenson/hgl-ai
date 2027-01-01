//! How full the hub's file store and its memory store are, and when they will be full
//! (hgl-ai#8402). A full store refuses every write, so every unit stops at once.
//!
//! The figures are the hub's own, of `/jsz` on its monitor port. The port is on the hub's
//! host, where the watcher runs, and needs no key and no right on the hub. Install writes its
//! address there as `[hub_store] monitor` of the host file.

use std::fmt::Write as _;
use std::net::SocketAddr;

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// Totals, limits and each stream's size, in one answer.
const PATH: &str = "/jsz?streams=true&config=true";
const GIB: f64 = (1_u64 << 30) as f64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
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

/// The body of `/jsz` of the hub at `monitor`. One of more than `most` bytes is refused. The
/// caller limits the time.
pub async fn fetch(monitor: SocketAddr, most: u64) -> Result<Vec<u8>> {
    let mut socket = TcpStream::connect(monitor).await?;
    // To a request of HTTP/1.0 the body comes whole, and ends with the connection.
    let request = format!("GET {PATH} HTTP/1.0\r\nHost: {monitor}\r\n\r\n");
    socket.write_all(request.as_bytes()).await?;
    let mut answer = Vec::new();
    socket.take(most + 1).read_to_end(&mut answer).await?;
    ensure!(
        answer.len() as u64 <= most,
        "the hub's /jsz is over {most} bytes"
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

/// When to raise an alarm. The defaults are those of hgl-ai#8402.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// The share, in percent, from which there is the first alarm.
    pub high_percent: u64,
    /// The share from which there is the urgent one.
    pub critical_percent: u64,
    /// The urgent one comes too where the store is full in less than this.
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

/// What was in use at one look.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sample {
    /// Seconds since 1970, UTC.
    pub at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<u64>,
}

impl Sample {
    fn of(&self, store: Store) -> Option<u64> {
        match store {
            Store::File => self.file,
            Store::Memory => self.memory,
        }
    }
}

/// The looks that growth is measured from, oldest first. The ledger keeps them, so a restart
/// does not begin again.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Samples(Vec<Sample>);

impl Samples {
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

    /// How many bytes `store` grew in an hour, from the newest sample that is at least `over`
    /// old. None before there is one: a shorter time would make a burst look like a trend.
    fn growth(&self, store: Store, used: u64, now: DateTime<Utc>, over: TimeDelta) -> Option<i64> {
        let now = now.timestamp();
        let base = self.0.iter().rev().find(|s| old_enough(s, now, over))?;
        let grown = i128::from(used) - i128::from(base.of(store)?);
        i64::try_from(grown * 3600 / i128::from(now - base.at)).ok()
    }
}

fn old_enough(sample: &Sample, now: i64, over: TimeDelta) -> bool {
    now - sample.at >= over.num_seconds().max(1)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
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

/// One alarm that holds now.
#[derive(Debug, Clone, PartialEq)]
pub struct Alarm {
    pub store: Store,
    pub level: Level,
    pub used: u64,
    pub limit: u64,
    /// Bytes in an hour, once it can be measured.
    pub growth: Option<i64>,
    /// Hours until the store is full, where it grows.
    pub hours_left: Option<f64>,
    /// The three largest streams.
    pub largest: Vec<(String, u64)>,
}

impl Alarm {
    /// The incident. The two levels are two incidents: the first alarm stays one alarm while
    /// the urgent one comes and ends.
    pub fn key(&self) -> String {
        format!("hub_store:{}:{}", self.store.as_str(), self.level.as_str())
    }

    /// The line that the operator gets.
    pub fn summary(&self) -> String {
        let gib = |n: u64| format!("{:.1} GiB", n as f64 / GIB);
        let percent = u128::from(self.used) * 100 / u128::from(self.limit);
        let mut line = format!(
            "the hub's {} store is {}: {percent}% used, {} of {}",
            self.store.as_str(),
            self.level.as_str(),
            gib(self.used),
            gib(self.limit),
        );
        match self.growth {
            Some(growth) => write!(line, ", {:+.1} GiB an hour", growth as f64 / GIB),
            None => write!(line, ", growth not measured yet"),
        }
        .expect("string write");
        if let Some(hours) = self.hours_left {
            write!(line, ", full in {hours:.1} hours").expect("string write");
        }
        if !self.largest.is_empty() {
            let rows = self.largest.iter();
            let rows: Vec<String> = rows
                .map(|(n, size)| format!("{n} {}", gib(*size)))
                .collect();
            write!(line, "; largest: {}", rows.join(", ")).expect("string write");
        }
        line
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
        let hours_left = growth.filter(|g| *g > 0).map(|g| free as f64 / g as f64);
        let from = |percent: u64| {
            u128::from(usage.used) * 100 >= u128::from(percent) * u128::from(usage.limit)
        };
        let soon = hours_left.is_some_and(|h| h * 3600.0 < limits.full_within.num_seconds() as f64);
        for (level, holds) in [
            (Level::High, from(limits.high_percent)),
            (Level::Critical, from(limits.critical_percent) || soon),
        ] {
            if holds {
                alarms.push(Alarm {
                    store,
                    level,
                    used: usage.used,
                    limit: usage.limit,
                    growth,
                    hours_left,
                    largest: usage.streams.iter().take(3).cloned().collect(),
                });
            }
        }
    }
    alarms
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const G: u64 = 1 << 30;

    /// The hub's answer with a file store of 64 GiB and a memory store of 4 GiB.
    fn jsz(file: u64, memory: u64) -> Value {
        let stream = |name: &str, storage: &str, bytes: u64| json!({"name": name, "config": {"storage": storage}, "state": {"bytes": bytes}});
        json!({
            "storage": file, "memory": memory,
            "config": {"max_storage": 64 * G, "max_memory": 4 * G},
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

    /// A hub that is looked at each five minutes of virtual time.
    struct Hub {
        now: DateTime<Utc>,
        samples: Samples,
        active: Vec<String>,
    }

    impl Hub {
        fn new() -> Self {
            Self {
                now: DateTime::from_timestamp(1_800_000_000, 0).unwrap(),
                samples: Samples::default(),
                active: Vec::new(),
            }
        }

        /// The alarms at a look, and the keys of those that the look before did not have.
        fn look(&mut self, file: u64) -> (Vec<Alarm>, Vec<String>) {
            self.now += TimeDelta::minutes(5);
            let limits = Limits::default();
            let reading = reading(file, 0);
            self.samples.add(&reading, self.now, limits.growth_over);
            let alarms = evaluate(&reading, &self.samples, &limits, self.now);
            let keys: Vec<String> = alarms.iter().map(Alarm::key).collect();
            let new = keys.iter().filter(|k| !self.active.contains(k));
            let new = new.cloned().collect();
            self.active = keys;
            (alarms, new)
        }
    }

    #[test]
    fn a_steady_store_gives_nothing_below_the_share_and_one_alarm_above_it() {
        let mut hub = Hub::new();
        let share = (64 * G * 70).div_ceil(100);
        for _ in 0..20 {
            assert_eq!(hub.look(share - 1).0, []);
        }
        // The step over the share is a growth of a byte.
        let mut new = Vec::new();
        for _ in 0..20 {
            new.extend(hub.look(share).1);
        }
        assert_eq!(new, ["hub_store:file:high"]);
        assert_eq!(hub.look(share - 1).0, []);
        assert_eq!(hub.look(share).1, ["hub_store:file:high"]);
    }

    #[test]
    fn fast_growth_is_urgent_before_any_share_and_ends_when_it_stops() {
        let mut hub = Hub::new();
        // 12 GiB an hour. At 16 GiB and more there are less than four hours left.
        let mut file = 16 * G;
        for look in 0..7 {
            let (alarms, _) = hub.look(file);
            // Seven looks are the first that span 30 minutes.
            assert_eq!(alarms.len(), usize::from(look == 6), "look {look}");
            file += G;
        }
        let (alarms, new) = hub.look(file);
        assert_eq!(new, Vec::<String>::new(), "no repeat");
        assert_eq!(alarms[0].level, Level::Critical);
        assert_eq!(alarms[0].growth, Some(12 * G as i64));
        assert_eq!(alarms[0].hours_left, Some(41.0 / 12.0));
        for _ in 0..6 {
            hub.look(file);
        }
        assert_eq!(hub.look(file).0, []);
    }

    #[test]
    fn the_second_share_is_urgent_without_growth_and_leaves_the_first_alarm_alone() {
        let mut hub = Hub::new();
        hub.look(50 * G);
        assert_eq!(hub.look(58 * G).1, ["hub_store:file:critical"]);
        let (alarms, new) = hub.look(50 * G);
        assert_eq!((alarms.len(), new.len()), (1, 0));
    }

    #[test]
    fn samples_stay_few_and_a_clock_that_was_set_back_measures_nothing() {
        let mut hub = Hub::new();
        for _ in 0..50 {
            hub.look(G);
        }
        assert_eq!(hub.samples.0.len(), 7);
        hub.now -= TimeDelta::days(1);
        assert_eq!(hub.look(20 * G).0, []);
        assert_eq!(hub.samples.0.len(), 1);
        let kept = serde_json::to_value(&hub.samples).unwrap();
        assert_eq!(
            serde_json::from_value::<Samples>(kept).unwrap(),
            hub.samples
        );
    }

    #[test]
    fn the_line_has_the_limit_the_use_the_growth_the_hours_and_the_three_largest() {
        let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let limits = Limits::default();
        let mut samples = Samples::default();
        samples.add(
            &reading(44 * G, 0),
            now - TimeDelta::hours(1),
            limits.growth_over,
        );
        let alarms = evaluate(&reading(56 * G, 3 * G), &samples, &limits, now);
        let lines: Vec<String> = alarms.iter().map(Alarm::summary).collect();
        let file = "87% used, 56.0 GiB of 64.0 GiB, +12.0 GiB an hour, full in 0.7 hours; \
                    largest: KV_doc_state 40.0 GiB, EVT 3.0 GiB, KV_doc_forge 2.0 GiB";
        assert_eq!(lines[0], format!("the hub's file store is high: {file}"));
        assert_eq!(
            lines[1],
            format!("the hub's file store is critical: {file}")
        );
        assert!(lines[2].starts_with("the hub's memory store is high: 75% used"));
        assert!(lines[2].ends_with("largest: REPLY 3.0 GiB"), "{}", lines[2]);
    }

    #[test]
    fn a_store_without_a_limit_is_left_out_and_an_answer_without_figures_is_an_error() {
        let mut one = jsz(G, G);
        one["config"]["max_memory"] = json!(0);
        let one = Reading::parse(one.to_string().as_bytes()).unwrap();
        assert!(one.file.is_some() && one.memory.is_none());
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
