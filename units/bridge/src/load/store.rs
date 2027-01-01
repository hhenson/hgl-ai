//! How full the hub's store is, as the hub states it on its monitor port
//! (hgl-ai#4021). Install's `doctor` reads the same figures and has the same
//! levels. The port needs no key.
use crate::tuning;
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::{net::SocketAddr, path::Path};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};

const TABLE: &str = "hub_store";

/// `[hub_store]`, which install writes on the hub's host alone.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Set {
    pub monitor: SocketAddr,
    warn_percent: u32,
    fail_percent: u32,
}

impl Set {
    /// None where the host file has no such table.
    pub fn read(file: &Path) -> Result<Option<Self>> {
        let table: Map<String, Value> = hgl_ai_kit::settings::load_from(file, TABLE)?;
        if table.is_empty() {
            return Ok(None);
        }
        let set = serde_json::from_value(Value::Object(table)).map_err(anyhow::Error::from);
        let set = set.and_then(Self::valid);
        set.map(Some)
            .with_context(|| format!("[{TABLE}] of {}", file.display()))
    }

    pub fn with_thresholds(&self, limits: tuning::Limits) -> Result<Self> {
        Self {
            monitor: self.monitor,
            warn_percent: limits.store_warn_percent.unwrap_or(self.warn_percent),
            fail_percent: limits.store_fail_percent.unwrap_or(self.fail_percent),
        }
        .valid()
    }

    /// By the rule that install has for the two.
    fn valid(self) -> Result<Self> {
        let (warn, fail) = (self.warn_percent, self.fail_percent);
        ensure!(
            1 <= warn && warn < fail && fail <= 100,
            "warn_percent ({warn}) must be at least 1 and below fail_percent ({fail}), \
             which is at most 100"
        );
        Ok(self)
    }

    fn level(&self, used: u64, limit: u64) -> &'static str {
        let from = |percent: u32| u128::from(used) * 100 >= u128::from(percent) * u128::from(limit);
        if from(self.fail_percent) {
            "fail"
        } else if from(self.warn_percent) {
            "warn"
        } else {
            "ok"
        }
    }

    /// `hub_store` of the document, from the body of `/varz`.
    pub fn stated(&self, varz: &[u8]) -> Result<Value> {
        let varz: Value = serde_json::from_slice(varz).context("the hub's /varz is not JSON")?;
        let store = &varz["jetstream"];
        let used = store["stats"]["storage"].as_u64();
        let limit = store["config"]["max_storage"].as_u64().filter(|n| *n > 0);
        let (used, limit) = used
            .zip(limit)
            .context("the hub does not state how full its store is")?;
        Ok(json!({"used_bytes":used,"limit_bytes":limit,"level":self.level(used, limit)}))
    }
}

/// The figures in force, for health.
impl std::fmt::Display for Set {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (warn, fail) = (self.warn_percent, self.fail_percent);
        write!(
            f,
            "the hub's store warns from {warn}% and fails from {fail}%"
        )
    }
}

#[async_trait::async_trait]
pub trait Port: Send + Sync {
    /// The body of `/varz`. An answer of more than `most` bytes is refused.
    async fn varz(&self, monitor: SocketAddr, most: u32) -> Result<Vec<u8>>;
}

/// The port of the hub that runs here.
pub struct Monitor;

#[async_trait::async_trait]
impl Port for Monitor {
    async fn varz(&self, monitor: SocketAddr, most: u32) -> Result<Vec<u8>> {
        let mut socket = TcpStream::connect(monitor).await?;
        // To a request of HTTP/1.0 the body comes whole, and ends with the connection.
        let request = format!("GET /varz HTTP/1.0\r\nHost: {monitor}\r\n\r\n");
        socket.write_all(request.as_bytes()).await?;
        let mut answer = Vec::new();
        let mut socket = socket.take(u64::from(most) + 1);
        socket.read_to_end(&mut answer).await?;
        ensure!(
            answer.len() as u64 <= u64::from(most),
            "it is over {most} bytes"
        );
        body(&answer).map(Into::into)
    }
}

fn body(answer: &[u8]) -> Result<&[u8]> {
    const END: &[u8] = b"\r\n\r\n";
    let end = answer.windows(END.len()).position(|w| w == END);
    let end = end.context("it is not HTTP")?;
    let head = String::from_utf8_lossy(&answer[..end]);
    let mut words = head.split_ascii_whitespace();
    let http = words.next().is_some_and(|w| w.starts_with("HTTP/1."));
    ensure!(http && words.next() == Some("200"), "it is not a 200");
    let body = &answer[end + END.len()..];
    for header in head.lines().skip(1) {
        let (name, value) = header.split_once(':').context("invalid HTTP header")?;
        if name.eq_ignore_ascii_case("Content-Length") {
            let value = value.trim();
            ensure!(
                value.bytes().all(|b| b.is_ascii_digit())
                    && value.parse::<usize>() == Ok(body.len()),
                "the monitor body differs from its Content-Length"
            );
        }
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> Result<Option<Set>> {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("host.toml");
        std::fs::write(&file, text).unwrap();
        Set::read(&file)
    }

    #[test]
    fn the_level_is_doctors() {
        let table = "[hub_store]\nmonitor='127.0.0.1:8323'\nwarn_percent=60\nfail_percent=85\n";
        let set = read(table).unwrap().unwrap();
        const LIMIT: u64 = 65536 << 20;
        // The least use that is `percent` of the limit.
        let least = |percent: u64| (LIMIT * percent).div_ceil(100);
        for (used, level) in [
            (0, "ok"),
            (least(59), "ok"),
            (least(60) - 1, "ok"),
            (least(60), "warn"),
            (least(84), "warn"),
            (least(85) - 1, "warn"),
            (least(85), "fail"),
            (least(101), "fail"),
            (u64::MAX, "fail"),
        ] {
            assert_eq!(set.level(used, LIMIT), level, "{used}");
        }
    }

    #[test]
    fn store_overrides_keep_the_local_monitor_and_require_an_ordered_pair() {
        let local =
            read("[hub_store]\nmonitor='127.0.0.1:8323'\nwarn_percent=60\nfail_percent=85\n")
                .unwrap()
                .unwrap();
        let mut limits = tuning::Limits {
            store_warn_percent: Some(70),
            ..Default::default()
        };
        let effective = local.with_thresholds(limits).unwrap();
        assert_eq!(effective.monitor, local.monitor);
        assert_eq!(effective.level(65, 100), "ok");
        limits.store_fail_percent = Some(69);
        assert!(local.with_thresholds(limits).is_err());
        assert_eq!(
            local
                .with_thresholds(Default::default())
                .unwrap()
                .level(65, 100),
            "warn"
        );
    }

    #[test]
    fn a_table_that_is_not_whole_and_valid_is_refused() {
        assert_eq!(read("[tree]\nwork_root='/work'\n").unwrap(), None);
        let table = |monitor: &str, warn: &str, fail: &str| {
            read(&format!(
                "[hub_store]\nmonitor={monitor}\nwarn_percent={warn}\nfail_percent={fail}\n"
            ))
        };
        let good = "'127.0.0.1:8323'";
        assert!(table(good, "1", "100").unwrap().is_some());
        for (monitor, warn, fail) in [
            ("'8323'", "60", "85"),
            ("8323", "60", "85"),
            (good, "0", "85"),
            (good, "85", "85"),
            (good, "60", "101"),
            (good, "-1", "85"),
            (good, "60.5", "85"),
            (good, "'60%'", "85"),
        ] {
            let error = table(monitor, warn, fail).unwrap_err();
            let error = format!("{error:#}");
            assert!(error.contains("[hub_store] of"), "{error}");
        }
        for text in [
            "hub_store=1\n",
            "[hub_store]\nwarn_percent=60\nfail_percent=85\n",
            "[hub_store]\nmonitor='127.0.0.1:8323'\nwarn_percent=60\n",
            "[hub_store\n",
        ] {
            assert!(read(text).is_err(), "{text}");
        }
    }

    #[test]
    fn only_a_whole_answer_of_the_hub_counts() {
        let answer = b"HTTP/1.0 200 OK\r\nContent-Type: application/json\r\n\r\n{\"a\":1}";
        assert_eq!(body(answer).unwrap(), b"{\"a\":1}");
        for n in [7, 8, 0] {
            let reply = format!("HTTP/1.0 200 OK\r\ncontent-length: {n}\r\n\r\n{{\"a\":1}}");
            assert_eq!(body(reply.as_bytes()).is_ok(), n == 7);
        }
        for bad in [
            "HTTP/1.0 404 Not Found\r\n\r\n{}",
            "HTTP/1.0 200 OK\r\n",
            "INFO {}\r\n\r\n200",
            "",
        ] {
            assert!(body(bad.as_bytes()).is_err(), "{bad}");
        }
        let table = "[hub_store]\nmonitor='127.0.0.1:8323'\nwarn_percent=60\nfail_percent=85\n";
        let set = read(table).unwrap().unwrap();
        let stated = |used: Value, limit: Value| {
            let varz =
                json!({"jetstream":{"config":{"max_storage":limit},"stats":{"storage":used}}});
            set.stated(varz.to_string().as_bytes())
        };
        assert_eq!(
            stated(json!(7), json!(10)).unwrap(),
            json!({"used_bytes":7,"limit_bytes":10,"level":"warn"})
        );
        for (used, limit) in [
            (json!(3), json!(0)),
            (json!(3), json!(-1)),
            (json!(null), json!(9)),
        ] {
            assert!(stated(used, limit).is_err());
        }
        assert!(set.stated(b"{}").is_err() && set.stated(b"{").is_err());
    }
}
