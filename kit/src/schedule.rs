//! Schedule rows of `doc.rules.v2`. The scheduler owns the search for firing instants.

use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;
use std::sync::LazyLock;

use chrono::{Datelike, NaiveDate};
use chrono_tz::Tz;
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::clock::parse_stamp;

/// Unix seconds, UTC.
pub type Secs = i64;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WireError {
    #[error("invalid timer name {0:?}")]
    TimerName(String),
}

static TIMER_NAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9_=-]{0,63}$").unwrap());

/// A schedule's name: one token, at most 64 characters.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct TimerName(String);

impl TimerName {
    pub fn new(s: impl Into<String>) -> Result<Self, WireError> {
        let s = s.into();
        if TIMER_NAME_RE.is_match(&s) {
            Ok(TimerName(s))
        } else {
            Err(WireError::TimerName(s))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for TimerName {
    type Error = WireError;
    fn try_from(s: String) -> Result<Self, WireError> {
        TimerName::new(s)
    }
}

impl From<TimerName> for String {
    fn from(n: TimerName) -> String {
        n.0
    }
}

impl FromStr for TimerName {
    type Err = WireError;
    fn from_str(s: &str) -> Result<Self, WireError> {
        TimerName::new(s)
    }
}

impl fmt::Display for TimerName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, Hash)]
pub enum ScheduleError {
    #[error("cron: {0}")]
    Cron(String),
    #[error("unknown time zone {0:?}")]
    Zone(String),
    #[error("window: {0}")]
    Window(String),
}

fn zone(name: &str) -> Result<Tz, ScheduleError> {
    name.parse::<Tz>()
        .map_err(|_| ScheduleError::Zone(name.to_string()))
}

/// A five-field cron expression in an IANA zone (TIMER-5). Fields: minute, hour, day
/// of month, month, day of week (0 or 7 is Sunday); each a list of `*`, `N`, `N-M`,
/// with an optional `/STEP`. When both day fields are restricted a day matches either,
/// as in Vixie cron. A local time that a zone change skips does not fire; one that it
/// repeats fires once, at its first instant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
#[serde(try_from = "CronSpec", into = "CronSpec")]
pub struct Cron {
    expr: String,
    tz: Tz,
    minutes: u64,
    hours: u64,
    doms: u64,
    months: u64,
    dows: u64,
    dom_any: bool,
    dow_any: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CronSpec {
    pub expr: String,
    pub tz: String,
}

impl TryFrom<CronSpec> for Cron {
    type Error = ScheduleError;
    fn try_from(s: CronSpec) -> Result<Self, ScheduleError> {
        Cron::new(&s.expr, &s.tz)
    }
}

impl From<Cron> for CronSpec {
    fn from(c: Cron) -> Self {
        CronSpec {
            expr: c.expr,
            tz: c.tz.name().to_string(),
        }
    }
}

fn cron_field(s: &str, lo: u32, hi: u32, what: &str) -> Result<(u64, bool), ScheduleError> {
    let bad = || ScheduleError::Cron(format!("{what} field {s:?}"));
    let mut bits = 0u64;
    for item in s.split(',') {
        let (range, step) = match item.split_once('/') {
            Some((r, st)) => {
                let st: u32 = st.parse().map_err(|_| bad())?;
                if st == 0 {
                    return Err(bad());
                }
                (r, Some(st))
            }
            None => (item, None),
        };
        let (a, b) = if range == "*" {
            (lo, hi)
        } else if let Some((a, b)) = range.split_once('-') {
            (a.parse().map_err(|_| bad())?, b.parse().map_err(|_| bad())?)
        } else {
            let a: u32 = range.parse().map_err(|_| bad())?;
            // `N/S` runs from N to the field's end.
            (a, if step.is_some() { hi } else { a })
        };
        if a < lo || b > hi || a > b {
            return Err(bad());
        }
        // `b <= hi < 64`, so each bit fits; a step past the range ends it, checked so
        // that a step near `u32::MAX` cannot wrap in release or panic in debug.
        let mut v = a;
        while v <= b {
            bits |= 1 << v;
            match v.checked_add(step.unwrap_or(1)) {
                Some(n) => v = n,
                None => break,
            }
        }
    }
    Ok((bits, s == "*"))
}

impl Cron {
    pub fn new(expr: &str, tz: &str) -> Result<Cron, ScheduleError> {
        let f: Vec<&str> = expr.split_whitespace().collect();
        if f.len() != 5 {
            return Err(ScheduleError::Cron(format!(
                "{expr:?}: expected five fields, found {}",
                f.len()
            )));
        }
        let (minutes, _) = cron_field(f[0], 0, 59, "minute")?;
        let (hours, _) = cron_field(f[1], 0, 23, "hour")?;
        let (doms, dom_any) = cron_field(f[2], 1, 31, "day-of-month")?;
        let (months, _) = cron_field(f[3], 1, 12, "month")?;
        let (mut dows, dow_any) = cron_field(f[4], 0, 7, "day-of-week")?;
        if dows & (1 << 7) != 0 {
            dows = (dows | 1) & !(1 << 7);
        }
        Ok(Cron {
            expr: f.join(" "),
            tz: zone(tz)?,
            minutes,
            hours,
            doms,
            months,
            dows,
            dom_any,
            dow_any,
        })
    }

    pub fn expr(&self) -> &str {
        &self.expr
    }

    pub fn tz(&self) -> &str {
        self.tz.name()
    }

    pub fn day_matches(&self, d: NaiveDate) -> bool {
        if self.months & (1 << d.month()) == 0 {
            return false;
        }
        let dom = self.doms & (1 << d.day()) != 0;
        let dow = self.dows & (1 << d.weekday().num_days_from_sunday()) != 0;
        match (self.dom_any, self.dow_any) {
            (true, true) => true,
            (true, false) => dow,
            (false, true) => dom,
            (false, false) => dom || dow,
        }
    }

    pub fn zone(&self) -> Tz {
        self.tz
    }

    pub fn hours(&self) -> impl DoubleEndedIterator<Item = u32> + '_ {
        (0..24).filter(|h| self.hours & (1 << h) != 0)
    }

    pub fn minutes(&self) -> impl DoubleEndedIterator<Item = u32> + '_ {
        (0..60).filter(|m| self.minutes & (1 << m) != 0)
    }
}

/// A day set and a time span within each of those days, in the window's zone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub struct Span {
    /// Bit 0 is Monday, bit 6 Sunday.
    pub days: u8,
    /// Minutes after local midnight, `start < end <= 1440`.
    pub start: u16,
    pub end: u16,
}

impl Span {
    /// `days` as `mon-fri`, `sat,sun` or `*`; `start` and `end` as `HH:MM` (`24:00` ends a day).
    pub fn parse(days: &str, start: &str, end: &str) -> Result<Span, ScheduleError> {
        const NAMES: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];
        let bad = |s: &str| ScheduleError::Window(format!("{s:?}"));
        let day = |s: &str| NAMES.iter().position(|n| *n == s).ok_or_else(|| bad(s));
        let mut bits = 0u8;
        for part in days.split(',') {
            if part == "*" {
                bits = 0x7f;
            } else if let Some((a, b)) = part.split_once('-') {
                let (a, b) = (day(a)?, day(b)?);
                if a > b {
                    return Err(bad(part));
                }
                (a..=b).for_each(|i| bits |= 1 << i);
            } else {
                bits |= 1 << day(part)?;
            }
        }
        let minute = |s: &str| -> Result<u16, ScheduleError> {
            let (h, m) = s.split_once(':').ok_or_else(|| bad(s))?;
            let (h, m): (u16, u16) = (
                h.parse().map_err(|_| bad(s))?,
                m.parse().map_err(|_| bad(s))?,
            );
            // The operands are bounded before the arithmetic: `24 * 60 + 59` fits.
            if h > 24 || m > 59 || h * 60 + m > 1440 {
                return Err(bad(s));
            }
            Ok(h * 60 + m)
        };
        let span = Span {
            days: bits,
            start: minute(start)?,
            end: minute(end)?,
        };
        if span.days == 0 || span.start >= span.end {
            return Err(bad(&format!("{days} {start}-{end}")));
        }
        Ok(span)
    }

    pub fn on(&self, d: NaiveDate) -> bool {
        self.days & (1 << d.weekday().num_days_from_monday()) != 0
    }
}

/// TIMER-8: spans by weekday and time in a zone, with excepted dates (local dates on
/// which the window is never active).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
#[serde(try_from = "WindowSpec", into = "WindowSpec")]
pub struct Window {
    tz: Tz,
    spans: Vec<Span>,
    except: BTreeSet<NaiveDate>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowSpec {
    pub tz: String,
    pub spans: Vec<Span>,
    #[serde(default)]
    pub except: BTreeSet<NaiveDate>,
}

impl TryFrom<WindowSpec> for Window {
    type Error = ScheduleError;
    fn try_from(s: WindowSpec) -> Result<Self, ScheduleError> {
        Window::new(&s.tz, s.spans, s.except)
    }
}

impl From<Window> for WindowSpec {
    fn from(w: Window) -> Self {
        WindowSpec {
            tz: w.tz.name().to_string(),
            spans: w.spans,
            except: w.except,
        }
    }
}

impl Window {
    pub fn new(
        tz: &str,
        spans: Vec<Span>,
        except: BTreeSet<NaiveDate>,
    ) -> Result<Window, ScheduleError> {
        if spans.is_empty() {
            return Err(ScheduleError::Window("no spans".into()));
        }
        if spans
            .iter()
            .any(|s| s.days == 0 || s.start >= s.end || s.end > 1440)
        {
            return Err(ScheduleError::Window("a span is empty".into()));
        }
        Ok(Window {
            tz: zone(tz)?,
            spans,
            except,
        })
    }

    pub fn tz(&self) -> &str {
        self.tz.name()
    }

    pub fn zone(&self) -> Tz {
        self.tz
    }

    pub fn spans(&self) -> &[Span] {
        &self.spans
    }

    pub fn except(&self) -> &BTreeSet<NaiveDate> {
        &self.except
    }
}

/// TIMER-5's schedule forms, as `def` holds them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
#[serde(rename_all = "lowercase")]
pub enum Schedule {
    /// Fixed rate on multiples of `period` since the epoch plus `offset`.
    Every {
        period: Secs,
        offset: Secs,
    },
    /// Fixed delay from the previous outcome; the first fire `first` after acceptance.
    After {
        period: Secs,
        first: Secs,
    },
    Cron(Cron),
    /// Once (`at`, or `in` computed when accepted).
    At {
        at: Secs,
    },
    /// A level; each boundary is a fire.
    Window(Window),
}

/// Shortest supported period in seconds.
pub const MIN_PERIOD: Secs = 10;

/// A schedule's timing specification (ticks only: no delivery, no claims, no outcomes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub struct ScheduleSpec {
    pub schedule: Schedule,
    /// How long a published tick remains fresh (`not_after = fired_at + not_after`).
    pub not_after: Secs,
    /// Maximum lateness for a catch-up tick; slots older than this are skipped and counted.
    pub grace: Secs,
}

impl ScheduleSpec {
    pub fn check(&self) -> Result<(), String> {
        self.check_with_min_period(MIN_PERIOD)
    }

    pub fn check_with_min_period(&self, min_period: Secs) -> Result<(), String> {
        if self.not_after <= 0 {
            return Err("not_after must be positive".into());
        }
        if self.grace < 0 {
            return Err("grace must not be negative".into());
        }
        match &self.schedule {
            Schedule::Every { period, .. } => {
                let min_period = min_period.max(MIN_PERIOD);
                if *period < min_period {
                    return Err(format!("period must be at least {min_period}s"));
                }
            }
            Schedule::After { .. } => {
                return Err(
                    "fixed-delay `after` schedules are not supported by the ticks-only scheduler"
                        .into(),
                );
            }
            Schedule::Cron(_) | Schedule::At { .. } | Schedule::Window(_) => {}
        }
        Ok(())
    }
}

/// Schedule definition row in `doc.rules.v2` (`schedules.<name>`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleDef {
    pub name: TimerName,
    pub spec: ScheduleSpec,
    /// Who added or updated this schedule.
    pub by: String,
    /// UTC stamp (`YYYYMMDDTHHMMSSZ`) when added or updated.
    pub at: String,
}

impl ScheduleDef {
    pub fn check(&self) -> Result<(), String> {
        self.check_with_min_period(MIN_PERIOD)
    }

    /// Validate a row against its map key and the caller's effective period floor.
    pub fn check_for_key(&self, key: &str, min_period: Secs) -> Result<(), String> {
        if self.name.as_str() != key {
            return Err("schedule name mismatch".into());
        }
        self.check_with_min_period(min_period)
    }

    pub fn check_with_min_period(&self, min_period: Secs) -> Result<(), String> {
        self.spec.check_with_min_period(min_period)?;
        if self.by.is_empty() || self.by.len() > 64 {
            return Err("schedule author must be 1 to 64 bytes".into());
        }
        parse_stamp(&self.at).ok_or("invalid schedule stamp")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn row(schedule: Value) -> Value {
        json!({
            "name": "work_a=1",
            "spec": {"schedule": schedule, "not_after": 300, "grace": 0},
            "by": "owner",
            "at": "20261218T000000Z"
        })
    }

    #[test]
    fn cron_rows_keep_the_wire_form_and_expose_the_selected_fields() {
        let mut wire = row(json!({"cron": {"expr": "5/15  9-10 1 * 7", "tz": "UTC"}}));
        let def: ScheduleDef = serde_json::from_value(wire.clone()).unwrap();
        def.check_for_key("work_a=1", MIN_PERIOD).unwrap();
        wire["spec"]["schedule"]["cron"]["expr"] = json!("5/15 9-10 1 * 7");
        assert_eq!(serde_json::to_value(&def).unwrap(), wire);
        let Schedule::Cron(cron) = def.spec.schedule else {
            panic!("expected cron");
        };
        assert_eq!(cron.hours().rev().collect::<Vec<_>>(), [10, 9]);
        assert_eq!(cron.minutes().collect::<Vec<_>>(), [5, 20, 35, 50]);
        // Either the first of the month or Sunday.
        assert!(cron.day_matches(NaiveDate::from_ymd_opt(2027, 1, 1).unwrap()));
        assert!(cron.day_matches(NaiveDate::from_ymd_opt(2027, 1, 3).unwrap()));
        assert!(!cron.day_matches(NaiveDate::from_ymd_opt(2027, 1, 4).unwrap()));
        assert_eq!(
            Cron::new("5/4294967295 * * * *", "UTC")
                .unwrap()
                .minutes()
                .collect::<Vec<_>>(),
            [5]
        );
        for expr in [
            "* * * *",
            "*/0 * * * *",
            "60 * * * *",
            "* * * * 0-4294967295",
        ] {
            assert!(Cron::new(expr, "UTC").is_err(), "{expr}");
        }
        assert!(Cron::new("* * * * *", "No/Zone").is_err());
    }

    #[test]
    fn window_rows_validate_spans_and_preserve_local_dates() {
        let span = Span::parse("mon-fri", "09:00", "24:00").unwrap();
        let wire = row(json!({"window": {
            "tz": "Europe/Paris", "spans": [span], "except": ["2027-01-01"]
        }}));
        let def: ScheduleDef = serde_json::from_value(wire.clone()).unwrap();
        def.check().unwrap();
        assert_eq!(serde_json::to_value(&def).unwrap(), wire);
        let Schedule::Window(window) = def.spec.schedule else {
            panic!("expected window");
        };
        assert_eq!(window.spans()[0].days, 31);
        assert_eq!(window.spans()[0].end, 1440);
        assert!(
            window
                .except()
                .contains(&NaiveDate::from_ymd_opt(2027, 1, 1).unwrap())
        );
        for spans in [
            json!([]),
            json!([{"days": 0, "start": 0, "end": 1}]),
            json!([{"days": 1, "start": 1, "end": 1}]),
            json!([{"days": 1, "start": 0, "end": 1441}]),
        ] {
            let bad = row(json!({"window": {"tz": "UTC", "spans": spans}}));
            assert!(serde_json::from_value::<ScheduleDef>(bad).is_err());
        }
    }

    #[test]
    fn row_checks_key_period_freshness_author_and_stamp() {
        let wire = row(json!({"every": {"period": 10, "offset": -1}}));
        let mut def: ScheduleDef = serde_json::from_value(wire.clone()).unwrap();
        def.check().unwrap();
        assert!(def.check_for_key("other", MIN_PERIOD).is_err());
        assert!(def.check_with_min_period(11).is_err());
        def.spec.schedule = Schedule::Every {
            period: 9,
            offset: 0,
        };
        assert!(def.check_with_min_period(1).is_err());
        def.spec.schedule = Schedule::After {
            period: 60,
            first: 10,
        };
        assert!(def.check().is_err());
        def.spec.schedule = Schedule::At { at: 0 };
        def.check().unwrap();
        def.spec.grace = -1;
        assert!(def.check().is_err());
        def.spec.grace = 0;
        def.spec.not_after = 0;
        assert!(def.check().is_err());
        def.spec.not_after = 1;
        def.by = "é".repeat(33);
        assert!(def.check().is_err());
        def.by = "owner".into();
        def.at = "20260230T000000Z".into();
        assert!(def.check().is_err());
        let mut bad = wire;
        bad["name"] = json!("bad.name");
        assert!(serde_json::from_value::<ScheduleDef>(bad).is_err());
    }
}
