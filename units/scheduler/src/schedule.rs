//! Schedule arithmetic of the hub timer service (moved from v2
//! `crates/proto/src/timer/schedule.rs` at `96f595fd`).
//! Pure: every function takes the instant it is asked about. Instants are Unix seconds.

use std::collections::BTreeSet;
use std::fmt;

use chrono::{
    DateTime, Datelike, Duration, LocalResult, NaiveDate, NaiveDateTime, NaiveTime, Offset,
    TimeZone, Timelike, Utc,
};
use chrono_tz::Tz;
use hgl_ai_kit::clock::utc_stamp;
use serde::{Deserialize, Serialize};

/// Unix seconds, UTC.
pub type Secs = i64;

/// How far ahead a calendar search looks: eight years and a day, so a 29 February
/// across a skipped leap year (2096 to 2104) is still found.
const SEARCH_DAYS: i64 = 8 * 366 + 1;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, Hash)]
pub enum ScheduleError {
    #[error("cron: {0}")]
    Cron(String),
    #[error("unknown time zone {0:?}")]
    Zone(String),
    #[error("window: {0}")]
    Window(String),
    #[error("{0}")]
    Invalid(String),
}

fn utc(t: Secs) -> DateTime<Utc> {
    Utc.timestamp_opt(t, 0)
        .single()
        .unwrap_or(DateTime::<Utc>::MIN_UTC)
}

fn zone(name: &str) -> Result<Tz, ScheduleError> {
    name.parse::<Tz>()
        .map_err(|_| ScheduleError::Zone(name.to_string()))
}

/// A wall-clock time in `tz` to an instant. A repeated time is its first instant; a
/// skipped one is `None`.
fn local_first(tz: Tz, at: NaiveDateTime) -> Option<Secs> {
    match tz.from_local_datetime(&at) {
        LocalResult::Single(x) | LocalResult::Ambiguous(x, _) => Some(x.timestamp()),
        LocalResult::None => None,
    }
}

/// The next multiple of `period` after `t`, counted from the epoch plus `offset`.
pub fn next_every(period: Secs, offset: Secs, t: Secs) -> Option<Secs> {
    let p = i128::from(period.max(1));
    let t = i128::from(t);
    let offset = i128::from(offset);
    Secs::try_from(t + p - (t - offset).rem_euclid(p)).ok()
}

/// Fixed-delay `after` with exponential backoff: `first` after a failure, doubling with
/// each failure in a row up to `period`; `period` otherwise.
pub fn next_after(period: Secs, first: Secs, outcome_at: Secs, fails: u32) -> Secs {
    if fails == 0 {
        return outcome_at + period;
    }
    let shift = (fails - 1).min(40);
    let wait = first.max(1).saturating_mul(1i64 << shift).min(period);
    outcome_at + wait
}

/// A five-field cron expression in an IANA zone. Fields: minute, hour, day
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

    fn day_matches(&self, d: NaiveDate) -> bool {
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

    /// The first firing instant after `t`, or `None` when the expression names no
    /// existing time within eight years (`0 0 30 2 *`).
    pub fn next_after(&self, t: Secs) -> Option<Secs> {
        let mut date = utc(t).with_timezone(&self.tz).date_naive();
        for _ in 0..SEARCH_DAYS {
            if self.day_matches(date) {
                for h in (0..24).filter(|h| self.hours & (1 << h) != 0) {
                    for m in (0..60).filter(|m| self.minutes & (1 << m) != 0) {
                        let at = date.and_time(NaiveTime::from_hms_opt(h, m, 0)?);
                        // Wall-clock order is instant order here: only first instants
                        // of repeated times are taken, and those precede the times after
                        // the repeat.
                        if let Some(x) = local_first(self.tz, at).filter(|&x| x > t) {
                            return Some(x);
                        }
                    }
                }
            }
            date = date.succ_opt()?;
        }
        None
    }

    /// The last firing instant at or before `t`, within eight years. The search starts
    /// a local day after `t`'s: after a change that turns the clock back into the
    /// previous day, that day's midnight may already have passed.
    pub fn at_or_before(&self, t: Secs) -> Option<Secs> {
        let mut date = utc(t).with_timezone(&self.tz).date_naive().succ_opt()?;
        for _ in 0..SEARCH_DAYS {
            if self.day_matches(date) {
                for h in (0..24).rev().filter(|h| self.hours & (1 << h) != 0) {
                    for m in (0..60).rev().filter(|m| self.minutes & (1 << m) != 0) {
                        let at = date.and_time(NaiveTime::from_hms_opt(h, m, 0)?);
                        // Descending wall-clock order is descending instant order for
                        // first instants (see `next_after`).
                        if let Some(x) = local_first(self.tz, at).filter(|&x| x <= t) {
                            return Some(x);
                        }
                    }
                }
            }
            date = date.pred_opt()?;
        }
        None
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

    fn on(&self, d: NaiveDate) -> bool {
        self.days & (1 << d.weekday().num_days_from_monday()) != 0
    }
}

/// Spans by weekday and time in a zone, with excepted dates (local dates on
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

/// A window's level at an instant: `since` and `until` are the boundaries around it,
/// `None` when there is none within the search horizon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub struct Level {
    pub active: bool,
    pub since: Option<Secs>,
    pub until: Option<Secs>,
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

    /// Whether the window is active at `t`.
    pub fn active_at(&self, t: Secs) -> bool {
        let local = utc(t).with_timezone(&self.tz);
        let d = local.date_naive();
        if self.except.contains(&d) {
            return false;
        }
        let tod = local.num_seconds_from_midnight() as i64;
        self.spans
            .iter()
            .any(|s| s.on(d) && i64::from(s.start) * 60 <= tod && tod < i64::from(s.end) * 60)
    }

    /// Every instant at which a local `(date, minute)` begins: both instants of a time
    /// that a zone change repeats; for a skipped time, the instant the skip ends.
    fn instants(&self, d: NaiveDate, minute: u16) -> Vec<Secs> {
        let Some(midnight) = d.and_hms_opt(0, 0, 0) else {
            return Vec::new();
        };
        for extra in 0..=2880 {
            let Some(at) =
                midnight.checked_add_signed(Duration::minutes(i64::from(minute) + extra))
            else {
                break;
            };
            match self.tz.from_local_datetime(&at) {
                LocalResult::Single(x) => return vec![x.timestamp()],
                LocalResult::Ambiguous(a, b) => return vec![a.timestamp(), b.timestamp()],
                LocalResult::None => {}
            }
        }
        Vec::new()
    }

    fn offset(&self, t: Secs) -> i32 {
        utc(t)
            .with_timezone(&self.tz)
            .offset()
            .fix()
            .local_minus_utc()
    }

    /// The instants within local day `d` at which the zone's offset changes: the wall
    /// clock jumps there, so the level may change though no span edge is crossed.
    fn transitions(&self, d: NaiveDate) -> Vec<Secs> {
        let first = |d: NaiveDate| self.instants(d, 0).first().copied();
        let (Some(a), Some(b)) = (first(d), d.succ_opt().and_then(first)) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let mut lo = a;
        while lo < b {
            let hi = (lo + 1800).min(b);
            if self.offset(lo) != self.offset(hi) {
                // The first second with the new offset.
                let (mut x, mut y) = (lo, hi);
                while y - x > 1 {
                    let m = x + (y - x) / 2;
                    if self.offset(m) == self.offset(lo) {
                        x = m;
                    } else {
                        y = m;
                    }
                }
                out.push(y);
            }
            lo = hi;
        }
        out
    }

    /// Every instant of local day `d` at which the level may change, in order: its
    /// midnight, each span edge on both sides of a repeated time, and each offset
    /// change.
    fn day_candidates(&self, d: NaiveDate) -> Vec<Secs> {
        let mut out = self.instants(d, 0);
        for s in self.spans.iter().filter(|s| s.on(d)) {
            out.extend(self.instants(d, s.start));
            out.extend(self.instants(d, s.end));
        }
        out.extend(self.transitions(d));
        out.sort_unstable();
        out.dedup();
        out
    }

    /// The first instant after `t` at which the level differs from the level at `t`.
    ///
    /// Local days overlap where the clock goes back (a day's repeated `24:00` falls
    /// after the next day's first minutes), so candidates are taken in instant order:
    /// one is decided only once no later day can hold an earlier one. Every candidate
    /// of a day is at or after the first instant of its midnight.
    pub fn next_boundary(&self, t: Secs) -> Option<Secs> {
        let now = self.active_at(t);
        let mut d = utc(t).with_timezone(&self.tz).date_naive().pred_opt()?;
        let mut pending = BTreeSet::new();
        for _ in 0..SEARCH_DAYS {
            pending.extend(self.day_candidates(d));
            let next = d.succ_opt()?;
            let bound = self.instants(next, 0).first().copied().unwrap_or(Secs::MAX);
            while let Some(c) = pending.first().copied().filter(|&c| c < bound) {
                pending.pop_first();
                if c > t && self.active_at(c) != now {
                    return Some(c);
                }
            }
            d = next;
        }
        None
    }

    /// The last instant at or before `t` at which the level became what it is at `t`.
    /// The mirror of [`Window::next_boundary`]: every candidate of a day is at or before
    /// the last instant of the next day's midnight.
    pub fn last_boundary(&self, t: Secs) -> Option<Secs> {
        let now = self.active_at(t);
        let mut d = utc(t).with_timezone(&self.tz).date_naive().succ_opt()?;
        let mut pending = BTreeSet::new();
        for _ in 0..SEARCH_DAYS {
            pending.extend(self.day_candidates(d));
            let bound = self.instants(d, 0).last().copied().unwrap_or(Secs::MIN);
            while let Some(c) = pending.last().copied().filter(|&c| c > bound) {
                pending.pop_last();
                if c <= t && self.active_at(c) == now && self.active_at(c - 1) != now {
                    return Some(c);
                }
            }
            d = d.pred_opt()?;
        }
        None
    }

    pub fn level(&self, t: Secs) -> Level {
        Level {
            active: self.active_at(t),
            since: self.last_boundary(t),
            until: self.next_boundary(t),
        }
    }
}

/// Schedule forms, as `doc.rules.schedules` holds them.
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

impl Schedule {
    /// Forms whose slots are fixed instants, independent of outcomes.
    pub fn is_slotted(&self) -> bool {
        matches!(
            self,
            Schedule::Every { .. } | Schedule::Cron(_) | Schedule::Window(_)
        )
    }

    pub fn is_one_shot(&self) -> bool {
        matches!(self, Schedule::At { .. })
    }

    /// The first slot after `t` for a slotted form; `None` for `after` and `at`, or when
    /// a calendar has none.
    pub fn slot_after(&self, t: Secs) -> Option<Secs> {
        match self {
            Schedule::Every { period, offset } => next_every(*period, *offset, t),
            Schedule::Cron(c) => c.next_after(t),
            Schedule::Window(w) => w.next_boundary(t),
            Schedule::After { .. } | Schedule::At { .. } => None,
        }
    }

    /// `next` at acceptance, `now` being the instant of acceptance.
    pub fn first_next(&self, now: Secs) -> Option<Secs> {
        match self {
            Schedule::After { first, .. } => Some(now + first),
            Schedule::At { at } => Some(*at),
            _ => self.slot_after(now),
        }
    }

    /// The newest slot at or before `t` of a slotted form.
    pub fn slot_at_or_before(&self, t: Secs) -> Option<Secs> {
        match self {
            Schedule::Every { period, offset } => {
                let p = i128::from((*period).max(1));
                let t = i128::from(t);
                Secs::try_from(t - (t - i128::from(*offset)).rem_euclid(p)).ok()
            }
            Schedule::Cron(c) => c.at_or_before(t),
            Schedule::Window(w) => w.last_boundary(t),
            Schedule::After { .. } | Schedule::At { .. } => None,
        }
    }

    /// Slots in `[from, now]` for a slotted form, from `from` (itself a slot): how many,
    /// and the newest. Counting stops at `cap`; the newest is the newest whatever the
    /// cap, since a catch-up fires it and judges its grace by it.
    pub fn slots_due(&self, from: Secs, now: Secs, cap: u32) -> (u32, Option<Secs>) {
        if from > now || !self.is_slotted() {
            return (0, None);
        }
        if let Schedule::Every { period, .. } = self {
            let p = (*period).max(1);
            let n = (now - from) / p;
            return (
                u32::try_from(n + 1).unwrap_or(u32::MAX).min(cap),
                Some(from + n * p),
            );
        }
        let (mut n, mut newest, mut s) = (0u32, None, Some(from));
        while let Some(x) = s.filter(|&x| x <= now) {
            if n == cap {
                // More slots than counted: the newest is found from `now` itself.
                return (
                    n,
                    self.slot_at_or_before(now).filter(|&y| y >= x).or(newest),
                );
            }
            n += 1;
            newest = Some(x);
            s = self.slot_after(x);
        }
        (n, newest)
    }
}

impl fmt::Display for Schedule {
    /// The one-line form `st` carries (`after 3m`).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fn dur(s: Secs) -> String {
            match s {
                s if s % 86_400 == 0 => format!("{}d", s / 86_400),
                s if s % 3600 == 0 => format!("{}h", s / 3600),
                s if s % 60 == 0 => format!("{}m", s / 60),
                s => format!("{s}s"),
            }
        }
        match self {
            Schedule::Every { period, offset: 0 } => write!(f, "every {}", dur(*period)),
            Schedule::Every { period, offset } => {
                write!(f, "every {} +{}", dur(*period), dur(*offset))
            }
            Schedule::After { period, .. } => write!(f, "after {}", dur(*period)),
            Schedule::Cron(c) => write!(f, "cron {} {}", c.expr, c.tz.name()),
            Schedule::At { at } => write!(f, "at {}", utc_stamp(utc(*at))),
            Schedule::Window(w) => write!(f, "window {} ({} spans)", w.tz.name(), w.spans.len()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(s: &str) -> Secs {
        DateTime::parse_from_rfc3339(s).unwrap().timestamp()
    }

    fn peak() -> Window {
        Window::new(
            "UTC",
            vec![
                Span::parse("mon-fri", "01:00", "04:00").unwrap(),
                Span::parse("mon-fri", "06:00", "10:00").unwrap(),
            ],
            [NaiveDate::from_ymd_opt(2026, 10, 1).unwrap()].into(),
        )
        .unwrap()
    }

    #[test]
    fn every_falls_on_epoch_multiples_with_offset() {
        assert_eq!(next_every(300, 0, 0), Some(300));
        assert_eq!(next_every(300, 0, 299), Some(300));
        assert_eq!(next_every(300, 0, 300), Some(600));
        assert_eq!(next_every(300, 60, 300), Some(360));
        assert_eq!(next_every(300, 60, 359), Some(360));
        assert_eq!(next_every(300, 60, 360), Some(660));
        // Before the epoch, too: floor, not truncation.
        assert_eq!(next_every(300, 0, -1), Some(0));
        assert_eq!(next_every(60, i64::MIN, 0), Some(52));
        assert_eq!(next_every(60, 0, i64::MAX), None);
        let a = t("2026-12-03T10:07:12Z");
        assert_eq!(next_every(900, 0, a), Some(t("2026-12-03T10:15:00Z")));
        let s = Schedule::Every {
            period: 900,
            offset: 0,
        };
        assert_eq!(s.first_next(a), Some(t("2026-12-03T10:15:00Z")));
        assert_eq!(
            s.slots_due(t("2026-12-03T10:15:00Z"), t("2026-12-03T11:00:00Z"), 100),
            (4, Some(t("2026-12-03T11:00:00Z")))
        );
        assert_eq!(
            s.slots_due(t("2026-12-03T10:15:00Z"), t("2026-12-03T10:14:59Z"), 100),
            (0, None)
        );
    }

    #[test]
    fn after_waits_its_period_and_backs_off_from_first_after_failures() {
        assert_eq!(next_after(180, 30, 1000, 0), 1180);
        assert_eq!(next_after(180, 30, 1000, 1), 1030);
        assert_eq!(next_after(180, 30, 1000, 2), 1060);
        assert_eq!(next_after(180, 30, 1000, 3), 1120);
        assert_eq!(next_after(180, 30, 1000, 4), 1180);
        assert_eq!(next_after(180, 30, 1000, 60), 1180);
        let s = Schedule::After {
            period: 180,
            first: 30,
        };
        assert_eq!(s.first_next(1000), Some(1030));
        assert_eq!(s.slot_after(1000), None);
        assert_eq!(s.to_string(), "after 3m");
    }

    #[test]
    fn cron_fields_lists_ranges_and_steps() {
        let c = Cron::new("*/15 9-17 * * mon", "UTC");
        assert!(c.is_err(), "names are not accepted");
        let c = Cron::new("*/15 9-17 * * 1-5", "UTC").unwrap();
        // Friday 2026-12-04 17:50 -> Monday 09:00.
        assert_eq!(
            c.next_after(t("2026-12-04T17:50:00Z")),
            Some(t("2026-12-07T09:00:00Z"))
        );
        assert_eq!(
            c.next_after(t("2026-12-07T09:00:00Z")),
            Some(t("2026-12-07T09:15:00Z"))
        );
        let c = Cron::new("0 0 * * 7", "UTC").unwrap();
        assert_eq!(
            c.next_after(t("2026-12-03T00:00:00Z")),
            Some(t("2026-12-06T00:00:00Z"))
        );
        // Both day fields restricted: either matches.
        let c = Cron::new("0 12 1 * 1", "UTC").unwrap();
        assert_eq!(
            c.next_after(t("2026-12-01T12:00:00Z")),
            Some(t("2026-12-07T12:00:00Z"))
        );
        assert_eq!(
            c.next_after(t("2026-12-28T12:00:00Z")),
            Some(t("2027-01-01T12:00:00Z"))
        );
        // 29 February, across 2100 (not a leap year).
        let c = Cron::new("0 0 29 2 *", "UTC").unwrap();
        assert_eq!(
            c.next_after(t("2096-03-01T00:00:00Z")),
            Some(t("2104-02-29T00:00:00Z"))
        );
        // A date that never exists has no next.
        assert_eq!(Cron::new("0 0 30 2 *", "UTC").unwrap().next_after(0), None);
        for bad in [
            "* * * *",
            "60 * * * *",
            "* 24 * * *",
            "* * 0 * *",
            "*/0 * * * *",
            "5-1 * * * *",
        ] {
            assert!(Cron::new(bad, "UTC").is_err(), "{bad}");
        }
        assert!(matches!(
            Cron::new("* * * * *", "Mars/Olympus"),
            Err(ScheduleError::Zone(_))
        ));
    }

    #[test]
    fn cron_skips_a_time_a_zone_change_skips_and_fires_a_repeated_time_once() {
        // Europe/London: 2026-03-29 01:00 local does not exist (01:00 GMT -> 02:00 BST).
        let c = Cron::new("30 1 * * *", "Europe/London").unwrap();
        assert_eq!(
            c.next_after(t("2026-03-28T12:00:00Z")),
            Some(t("2026-03-30T00:30:00Z")),
            "01:30 on the spring-forward day is skipped"
        );
        // 2026-10-25 01:00-02:00 local happens twice (BST, then GMT): fires once, at the first.
        assert_eq!(
            c.next_after(t("2026-10-24T12:00:00Z")),
            Some(t("2026-10-25T00:30:00Z"))
        );
        assert_eq!(
            c.next_after(t("2026-10-25T00:30:00Z")),
            Some(t("2026-10-26T01:30:00Z")),
            "the repeat at 01:30 GMT does not fire"
        );
        // Every ten minutes through the repeated hour: the second pass fires nothing.
        let c = Cron::new("*/10 * * * *", "Europe/London").unwrap();
        assert_eq!(
            c.next_after(t("2026-10-25T00:50:00Z")),
            Some(t("2026-10-25T02:00:00Z"))
        );
        // America/New_York, the other hemisphere's rule set, same behaviour.
        let c = Cron::new("0 2 * * *", "America/New_York").unwrap();
        assert_eq!(
            c.next_after(t("2026-03-07T12:00:00Z")),
            Some(t("2026-03-09T06:00:00Z"))
        );
        let c = Cron::new("0 9 * * *", "America/New_York").unwrap();
        assert_eq!(
            c.next_after(t("2026-03-07T15:00:00Z")),
            Some(t("2026-03-08T13:00:00Z"))
        );
        let s = Schedule::Cron(Cron::new("0 9 * * *", "Europe/London").unwrap());
        assert_eq!(s.to_string(), "cron 0 9 * * * Europe/London");
        let json = serde_json::to_string(&s).unwrap();
        assert_eq!(serde_json::from_str::<Schedule>(&json).unwrap(), s);
    }

    #[test]
    fn window_levels_at_utc_weekday_weekend_and_excepted_date_boundaries() {
        let w = peak();
        // Monday 2026-12-07.
        assert!(!w.active_at(t("2026-12-07T00:59:59Z")));
        assert!(w.active_at(t("2026-12-07T01:00:00Z")));
        assert!(w.active_at(t("2026-12-07T03:59:59Z")));
        assert!(!w.active_at(t("2026-12-07T04:00:00Z")));
        assert!(w.active_at(t("2026-12-07T06:00:00Z")));
        assert!(!w.active_at(t("2026-12-07T10:00:00Z")));
        // Weekend.
        assert!(!w.active_at(t("2026-12-05T02:00:00Z")));
        assert!(!w.active_at(t("2026-12-06T07:00:00Z")));
        // Excepted Thursday 2026-10-01; the day before and after are normal.
        assert!(w.active_at(t("2026-09-30T02:00:00Z")));
        assert!(!w.active_at(t("2026-10-01T02:00:00Z")));
        assert!(w.active_at(t("2026-10-02T02:00:00Z")));

        // Boundaries: Friday's last span ends at 10:00, the next opens Monday 01:00.
        assert_eq!(
            w.next_boundary(t("2026-12-04T09:00:00Z")),
            Some(t("2026-12-04T10:00:00Z"))
        );
        assert_eq!(
            w.next_boundary(t("2026-12-04T10:00:00Z")),
            Some(t("2026-12-07T01:00:00Z"))
        );
        // The excepted day is skipped whole.
        assert_eq!(
            w.next_boundary(t("2026-09-30T10:00:00Z")),
            Some(t("2026-10-02T01:00:00Z"))
        );
        assert_eq!(
            w.level(t("2026-12-05T12:00:00Z")),
            Level {
                active: false,
                since: Some(t("2026-12-04T10:00:00Z")),
                until: Some(t("2026-12-07T01:00:00Z")),
            }
        );
        assert_eq!(
            w.level(t("2026-12-07T01:00:00Z")),
            Level {
                active: true,
                since: Some(t("2026-12-07T01:00:00Z")),
                until: Some(t("2026-12-07T04:00:00Z")),
            }
        );
        // As a schedule, each boundary is a slot.
        let s = Schedule::Window(w.clone());
        assert_eq!(
            s.first_next(t("2026-12-04T10:00:00Z")),
            Some(t("2026-12-07T01:00:00Z"))
        );
        assert_eq!(
            s.slots_due(t("2026-12-07T01:00:00Z"), t("2026-12-07T08:00:00Z"), 10),
            (3, Some(t("2026-12-07T06:00:00Z")))
        );
        let json = serde_json::to_string(&s).unwrap();
        assert_eq!(serde_json::from_str::<Schedule>(&json).unwrap(), s);
    }

    #[test]
    fn window_spans_follow_the_zone_across_its_changes() {
        let w = Window::new(
            "Europe/London",
            vec![Span::parse("*", "01:30", "02:30").unwrap()],
            BTreeSet::new(),
        )
        .unwrap();
        // Spring forward: 01:30 local does not exist; the span opens when the skip ends
        // (02:00 BST = 01:00 UTC) and closes at 02:30 BST.
        assert_eq!(
            w.next_boundary(t("2026-03-28T23:00:00Z")),
            Some(t("2026-03-29T01:00:00Z"))
        );
        assert_eq!(
            w.next_boundary(t("2026-03-29T01:00:00Z")),
            Some(t("2026-03-29T01:30:00Z"))
        );
        assert!(Window::new("UTC", vec![], BTreeSet::new()).is_err());
        assert!(Span::parse("fri-mon", "01:00", "02:00").is_err());
        assert!(Span::parse("mon", "02:00", "02:00").is_err());
        assert_eq!(Span::parse("sat,sun", "00:00", "24:00").unwrap().end, 1440);
    }

    /// Checks a window's level around `t`: `since <= t < until`, the level is the same
    /// at every minute between, and differs just before `since` and at `until`.
    fn check_level(w: &Window, t: Secs) {
        let a = w.active_at(t);
        let l = w.level(t);
        assert_eq!(l.active, a);
        let (since, until) = (l.since.unwrap(), l.until.unwrap());
        assert!(since <= t && t < until, "{t}: {since}..{until}");
        assert_ne!(w.active_at(until), a, "{t}: the level at until");
        assert_ne!(w.active_at(since - 1), a, "{t}: the level before since");
        let mut x = since;
        while x < until {
            assert_eq!(w.active_at(x), a, "{t}: {x} inside {since}..{until}");
            x += 60;
        }
    }

    #[test]
    fn window_boundaries_on_both_sides_of_a_clock_rollback() {
        let span = || vec![Span::parse("*", "01:30", "02:30").unwrap()];
        let w = Window::new("Europe/London", span(), BTreeSet::new()).unwrap();
        let steps = [
            ("2026-10-24T23:00:00Z", "2026-10-25T00:30:00Z"),
            ("2026-10-25T00:30:00Z", "2026-10-25T01:00:00Z"),
            ("2026-10-25T01:00:00Z", "2026-10-25T01:30:00Z"),
            ("2026-10-25T01:30:00Z", "2026-10-25T02:30:00Z"),
        ];
        for (from, to) in steps {
            assert_eq!(w.next_boundary(t(from)), Some(t(to)), "after {from}");
        }
        assert_eq!(
            w.last_boundary(t("2026-10-25T01:15:00Z")),
            Some(t("2026-10-25T01:00:00Z"))
        );
        assert_eq!(
            w.level(t("2026-10-25T00:45:00Z")),
            Level {
                active: true,
                since: Some(t("2026-10-25T00:30:00Z")),
                until: Some(t("2026-10-25T01:00:00Z")),
            }
        );
        for (zone, days) in [
            ("Europe/London", ["2026-03-29", "2026-10-25"]),
            ("America/New_York", ["2026-03-08", "2026-11-01"]),
            ("Australia/Lord_Howe", ["2026-04-05", "2026-10-04"]),
        ] {
            let w = Window::new(zone, span(), BTreeSet::new()).unwrap();
            for day in days {
                let mid = t(&format!("{day}T00:00:00Z"));
                let mut x = mid - 86_400;
                while x < mid + 86_400 {
                    check_level(&w, x);
                    x += 900;
                }
            }
        }
    }

    #[test]
    fn slots_due_keeps_the_newest_slot_past_the_cap() {
        let hourly = Schedule::Cron(Cron::new("0 * * * *", "UTC").unwrap());
        let from = t("2026-12-07T00:00:00Z");
        assert_eq!(
            hourly.slots_due(from, t("2026-12-07T05:00:00Z"), 2),
            (2, Some(t("2026-12-07T05:00:00Z")))
        );
        assert_eq!(
            hourly.slots_due(from, t("2026-12-07T05:30:00Z"), 2),
            (2, Some(t("2026-12-07T05:00:00Z")))
        );
        assert_eq!(
            hourly.slots_due(from, t("2026-12-07T05:30:00Z"), 100),
            (6, Some(t("2026-12-07T05:00:00Z")))
        );
        let s = Schedule::Window(peak());
        assert_eq!(
            s.slots_due(t("2026-12-07T01:00:00Z"), t("2026-12-07T08:00:00Z"), 1),
            (1, Some(t("2026-12-07T06:00:00Z")))
        );
        let every = Schedule::Every {
            period: 60,
            offset: 0,
        };
        assert_eq!(
            every.slots_due(60, 60 * 200_000, 100_000),
            (100_000, Some(60 * 200_000))
        );
        // The cron search back, across a skipped and a repeated local time.
        let c = Cron::new("30 1 * * *", "Europe/London").unwrap();
        assert_eq!(
            c.at_or_before(t("2026-03-30T00:00:00Z")),
            Some(t("2026-03-28T01:30:00Z"))
        );
        assert_eq!(
            c.at_or_before(t("2026-10-25T02:00:00Z")),
            Some(t("2026-10-25T00:30:00Z")),
            "the repeat is not a slot"
        );
    }

    #[test]
    fn parser_arithmetic_is_checked() {
        let c = Cron::new("5/4294967295 * * * *", "UTC").unwrap();
        assert_eq!(
            c.next_after(t("2026-12-07T00:00:00Z")),
            Some(t("2026-12-07T00:05:00Z"))
        );
        assert!(Cron::new("59/4294967295 23 * * *", "UTC").is_ok());
        assert!(Cron::new("4294967295/1 * * * *", "UTC").is_err());
        assert!(Cron::new("* * * * 0-4294967295", "UTC").is_err());
        for bad in ["9999:00", "65535:59", "1093:00", "25:00", "24:01"] {
            assert!(Span::parse("*", bad, "24:00").is_err(), "{bad}");
            assert!(Span::parse("*", "00:00", bad).is_err(), "{bad}");
        }
        assert_eq!(Span::parse("*", "00:00", "24:00").unwrap().end, 1440);
    }

    #[test]
    fn window_boundaries_in_instant_order_across_overlapping_local_days() {
        let w = Window::new(
            "America/Havana",
            vec![
                Span::parse("sat", "23:30", "24:00").unwrap(),
                Span::parse("sun", "00:10", "00:50").unwrap(),
            ],
            BTreeSet::new(),
        )
        .unwrap();
        assert!(w.active_at(t("2026-11-01T04:15:00Z")));
        assert_eq!(
            w.next_boundary(t("2026-11-01T04:15:00Z")),
            Some(t("2026-11-01T04:50:00Z"))
        );
        assert_eq!(
            w.last_boundary(t("2026-11-01T05:20:00Z")),
            Some(t("2026-11-01T05:10:00Z"))
        );
        let mid = t("2026-11-01T04:00:00Z");
        let mut x = mid - 86_400;
        while x < mid + 86_400 {
            check_level(&w, x);
            x += 300;
        }
    }

    #[test]
    fn cron_slot_before_a_rollback_into_the_previous_day() {
        let c = Cron::new("0 0 * * *", "America/St_Johns").unwrap();
        let at = t("2008-11-02T02:30:00Z");
        assert_eq!(c.next_after(at - 1), Some(at));
        assert_eq!(c.at_or_before(t("2008-11-02T03:00:00Z")), Some(at));
        assert_eq!(c.next_after(at), Some(t("2008-11-03T03:30:00Z")));
        let s = Schedule::Cron(c);
        assert_eq!(
            s.slots_due(t("2008-10-30T02:30:00Z"), t("2008-11-02T03:00:00Z"), 1),
            (1, Some(at))
        );
    }

    #[test]
    fn window_boundaries_across_vostok_seven_hour_midnight_gap() {
        let spans_list = vec![
            vec![Span::parse("*", "00:00", "08:00").unwrap()],
            vec![Span::parse("*", "01:00", "08:00").unwrap()],
            vec![Span::parse("*", "01:30", "02:30").unwrap()],
            vec![Span::parse("tue", "00:00", "24:00").unwrap()],
            vec![
                Span::parse("mon", "20:00", "24:00").unwrap(),
                Span::parse("tue", "00:00", "08:00").unwrap(),
            ],
        ];
        for spans in spans_list {
            let w = Window::new("Antarctica/Vostok", spans, BTreeSet::new()).unwrap();
            for day in ["1957-12-16", "1994-01-31", "1994-11-01", "2023-12-18"] {
                let mid = t(&format!("{day}T00:00:00Z"));
                let mut x = mid - 86_400;
                while x < mid + 86_400 {
                    check_level(&w, x);
                    x += 900;
                }
            }
        }
        // Explicitly verify the 1994-11-01 00:00Z boundary (07:00+07:00 after the 7h gap).
        let gap_open = Window::new(
            "Antarctica/Vostok",
            vec![Span::parse("*", "01:00", "08:00").unwrap()],
            BTreeSet::new(),
        )
        .unwrap();
        assert!(!gap_open.active_at(t("1994-10-31T23:59:59Z")));
        assert!(gap_open.active_at(t("1994-11-01T00:00:00Z")));
        assert_eq!(
            gap_open.next_boundary(t("1994-10-31T23:00:00Z")),
            Some(t("1994-11-01T00:00:00Z"))
        );
        assert_eq!(
            gap_open.next_boundary(t("1994-11-01T00:00:00Z")),
            Some(t("1994-11-01T01:00:00Z"))
        );
        assert_eq!(
            gap_open.last_boundary(t("1994-11-01T00:30:00Z")),
            Some(t("1994-11-01T00:00:00Z"))
        );

        // Full-day skip across the International Date Line (Pacific/Apia 2011-12-30).
        let apia = Window::new(
            "Pacific/Apia",
            vec![Span::parse("sat", "00:00", "08:00").unwrap()],
            BTreeSet::new(),
        )
        .unwrap();
        let mid = t("2011-12-30T10:00:00Z");
        let mut x = mid - 86_400;
        while x < mid + 86_400 {
            check_level(&apia, x);
            x += 900;
        }
    }
}
