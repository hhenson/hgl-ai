//! The clock: the envelope's time and every wait on a time. A unit gets it from its hub,
//! so a test drives it by hand and no unit test reads or waits on real time. v2's
//! `TickClock` (`crates/bus/src/tick.rs`), with its `UtcClock` and `ScriptedClock`,
//! and the compact stamp of `crates/proto/src/note.rs`.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use tokio::sync::watch;

pub type Time = DateTime<Utc>;

/// Read the host clock used for cap deadlines, when available.
pub fn host_monotonic() -> Option<std::time::Duration> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        #[cfg(target_os = "linux")]
        let clock = libc::CLOCK_MONOTONIC;
        #[cfg(target_os = "macos")]
        let clock = libc::CLOCK_UPTIME_RAW;
        let mut time = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: time is writable and the host supports the selected clock.
        let status = unsafe { libc::clock_gettime(clock, &mut time) };
        monotonic_duration(status, time.tv_sec.into(), time.tv_nsec.into())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    None
}

#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn monotonic_duration(status: i32, seconds: i128, nanos: i128) -> Option<std::time::Duration> {
    if status != 0 {
        return None;
    }
    Some(std::time::Duration::new(
        seconds.try_into().ok()?,
        nanos.try_into().ok()?,
    ))
}

#[async_trait]
pub trait Clock: Send + Sync {
    fn now(&self) -> Time;

    /// Return once the clock has reached `time`.
    async fn until(&self, time: Time);
}

/// Production wall clock backed by `chrono::Utc::now()`.
#[derive(Debug, Clone, Copy, Default)]
pub struct UtcClock;

#[async_trait]
impl Clock for UtcClock {
    fn now(&self) -> Time {
        Utc::now()
    }

    async fn until(&self, time: Time) {
        while let Ok(left) = (time - Utc::now()).to_std() {
            if left.is_zero() {
                break;
            }
            tokio::time::sleep(left).await;
        }
    }
}

/// Deterministic scripted clock for unit and integration tests: it moves only when it is
/// told to.
#[derive(Debug, Clone)]
pub struct ScriptedClock {
    now: Arc<watch::Sender<Time>>,
}

impl ScriptedClock {
    pub fn new(start: Time) -> Self {
        Self {
            now: Arc::new(watch::Sender::new(start)),
        }
    }

    /// 2026-12-18T00:00:00Z.
    pub fn at_epoch() -> Self {
        Self::new("2026-12-18T00:00:00Z".parse().expect("a time"))
    }

    pub fn set(&self, time: Time) {
        self.now.send_replace(time);
    }

    pub fn advance(&self, by: chrono::Duration) {
        self.now.send_modify(|t| *t += by);
    }
}

#[async_trait]
impl Clock for ScriptedClock {
    fn now(&self) -> Time {
        *self.now.borrow()
    }

    async fn until(&self, time: Time) {
        let mut rx = self.now.subscribe();
        // The sender lives as long as `self`, so the wait ends only at the time.
        let _ = rx.wait_for(|now| *now >= time).await;
    }
}

/// `t`, or the next whole second after it: a time that the compact stamp carries as it
/// is, so that the writer and a reader go by one time. A request's `until` and an
/// unskip's lease are of this form.
pub fn whole_second_up(t: Time) -> Time {
    use chrono::{SubsecRound, TimeDelta};
    match t.trunc_subsecs(0) {
        whole if whole == t => t,
        whole => whole + TimeDelta::seconds(1),
    }
}

/// UTC timestamp in the protocol's compact form, `YYYYMMDDTHHMMSSZ`.
pub fn utc_stamp(t: Time) -> String {
    t.format("%Y%m%dT%H%M%SZ").to_string()
}

/// A compact stamp read back: exactly `YYYYMMDDTHHMMSSZ`, ASCII digits, a real time.
pub fn parse_stamp(s: &str) -> Option<Time> {
    let b = s.as_bytes();
    let shape = b.len() == 16
        && b[8] == b'T'
        && b[15] == b'Z'
        && b[..8].iter().chain(&b[9..15]).all(u8::is_ascii_digit);
    if !shape {
        return None;
    }
    chrono::NaiveDateTime::parse_from_str(s, "%Y%m%dT%H%M%SZ")
        .ok()
        .map(|n| n.and_utc())
}

/// Serde for a [`Time`] as a compact stamp.
pub mod compact {
    use serde::{Deserialize, Deserializer, Serializer};

    use super::{Time, parse_stamp, utc_stamp};

    pub fn serialize<S: Serializer>(t: &Time, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&utc_stamp(*t))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Time, D::Error> {
        let s = String::deserialize(d)?;
        parse_stamp(&s)
            .ok_or_else(|| serde::de::Error::custom(format!("{s:?} is not YYYYMMDDTHHMMSSZ")))
    }

    pub mod option {
        use serde::{Deserialize, Deserializer, Serializer};

        use super::super::{Time, parse_stamp, utc_stamp};

        pub fn serialize<S: Serializer>(t: &Option<Time>, s: S) -> Result<S::Ok, S::Error> {
            match t {
                Some(t) => s.serialize_str(&utc_stamp(*t)),
                None => s.serialize_none(),
            }
        }

        pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Time>, D::Error> {
            // Present, it is a stamp: `null` is refused, as absent is `None`.
            let s = String::deserialize(d)?;
            parse_stamp(&s)
                .map(Some)
                .ok_or_else(|| serde::de::Error::custom(format!("{s:?} is not YYYYMMDDTHHMMSSZ")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_scripted_host_clock_reads() {
        assert_eq!(
            monotonic_duration(0, 5460, 40_000_000),
            Some(std::time::Duration::new(5460, 40_000_000)),
        );
        assert_eq!(monotonic_duration(-1, 5460, 40_000_000), None);
        assert_eq!(monotonic_duration(0, -1, 0), None);
        assert_eq!(monotonic_duration(0, 0, -1), None);
    }

    #[test]
    fn compact_stamps() {
        let t = ScriptedClock::at_epoch().now();
        assert_eq!(utc_stamp(t), "20261218T000000Z");
        assert_eq!(parse_stamp("20261218T000000Z"), Some(t));
        for bad in [
            "2026-12-18T00:00:00Z",
            "20261318T000000Z",
            "20261218T000000",
            "",
        ] {
            assert_eq!(parse_stamp(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_whole_second_is_kept_and_a_fraction_goes_up() {
        let t = ScriptedClock::at_epoch().now();
        assert_eq!(whole_second_up(t), t);
        let due = t + chrono::Duration::milliseconds(750);
        let whole = whole_second_up(due);
        assert_eq!(whole, t + chrono::Duration::seconds(1));
        assert_eq!(parse_stamp(&utc_stamp(whole)), Some(whole));
    }

    #[tokio::test]
    async fn a_manual_clock_waits_for_its_time() {
        let clock = ScriptedClock::at_epoch();
        let then = clock.now() + chrono::Duration::seconds(30);
        let waiting = tokio::spawn({
            let clock = clock.clone();
            async move { clock.until(then).await }
        });
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());
        clock.advance(chrono::Duration::seconds(30));
        waiting.await.unwrap();
        assert_eq!(clock.now(), then);
    }
}
