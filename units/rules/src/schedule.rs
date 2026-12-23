use crate::edit::line;
use chrono::NaiveDate;
use chrono_tz::Tz;
use hgl_ai_kit::clock::parse_stamp;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
/// Unix seconds, UTC.
pub type Secs = i64;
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
#[serde(deny_unknown_fields)]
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
}

/// A day set and a time span within each of those days, in the window's zone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
#[serde(deny_unknown_fields)]
pub struct Span {
    /// Bit 0 is Monday, bit 6 Sunday.
    pub days: u8,
    /// Minutes after local midnight, `start < end <= 1440`.
    pub start: u16,
    pub end: u16,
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
#[serde(deny_unknown_fields)]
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
}
/// TIMER-5's schedule forms, as `def` holds them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
#[serde(rename_all = "lowercase", deny_unknown_fields)]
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

pub const MIN_PERIOD: Secs = 10;
/// A schedule's timing specification (ticks only: no delivery, no claims, no outcomes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
#[serde(deny_unknown_fields)]
pub struct ScheduleSpec {
    pub schedule: Schedule,
    /// How long a published tick remains fresh (`not_after = fired_at + not_after`).
    pub not_after: Secs,
    /// Maximum lateness for a catch-up tick; slots older than this are skipped and counted.
    pub grace: Secs,
}

impl ScheduleSpec {
    pub fn check(&self) -> Result<(), String> {
        if self.not_after <= 0 {
            return Err("not_after must be positive".into());
        }
        if self.grace < 0 {
            return Err("grace must not be negative".into());
        }
        match &self.schedule {
            Schedule::Every { period, .. } => {
                if *period < MIN_PERIOD {
                    return Err(format!("period must be at least {MIN_PERIOD}s"));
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

/// Dynamic schedule definition stored in `HGL_STATE/schedule.def.<name>` by the owner
/// (console) or controller (`hgl-ai schedule add`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduleDef {
    pub name: String,
    pub spec: ScheduleSpec,
    /// Who added or updated this schedule.
    pub by: String,
    /// UTC stamp (`YYYYMMDDTHHMMSSZ`) when added or updated.
    pub at: String,
}

impl ScheduleDef {
    pub fn check(&self) -> Result<(), String> {
        self.spec.check()?;
        if !line(&self.by, 64) {
            return Err("schedule author must be one line of 1 to 64 bytes".into());
        }
        parse_stamp(&self.at).ok_or("invalid schedule stamp")?;
        Ok(())
    }
}
