//! When a schedule of the rules fires next, for `bridge status`. The scheduler alone decides
//! when it does. From v2 `crates/proto/src/timer/schedule.rs` (`next_every`, `Cron`), as far as
//! a time for a person needs it.
use super::*;
use chrono::{Datelike, NaiveDate, NaiveTime, Offset, TimeZone, Timelike};
use chrono_tz::Tz;
use std::collections::BTreeSet;

/// Eight years, in which every date that there is comes once.
const SEARCH_DAYS: usize = 8 * 366;

/// None: the rules have no such schedule, its form gives no one time, or no time is to come.
pub(super) fn next(rules: &Value, name: &str, now: Time) -> Option<Time> {
    let schedule = &rules["schedules"][name]["spec"]["schedule"];
    let at = |secs: i64| Time::from_timestamp(secs, 0);
    if let Some(every) = schedule.get("every") {
        let period = every["period"].as_i64()?.max(1);
        let offset = every["offset"].as_i64()?;
        let delta = offset.rem_euclid(period) - now.timestamp().rem_euclid(period);
        let wait = if delta > 0 { delta } else { period + delta };
        return at(now.timestamp().checked_add(wait)?);
    }
    if let Some(once) = schedule.get("at") {
        return at(once["at"].as_i64()?).filter(|at| *at > now);
    }
    if let Some(window) = schedule.get("window") {
        return next_window(window, now);
    }
    let cron = schedule.get("cron")?;
    next_cron(cron["expr"].as_str()?, cron["tz"].as_str()?, now)
}

/// Each minute holds the union of the weekdays on which it is active.
/// Walking UTC in order also visits the repeated minutes of a rollback.
fn next_window(window: &Value, now: Time) -> Option<Time> {
    let zone: Tz = window["tz"].as_str()?.parse().ok()?;
    let except: BTreeSet<NaiveDate> = match window.get("except") {
        Some(dates) => serde_json::from_value(dates.clone()).ok()?,
        None => BTreeSet::new(),
    };
    let mut week = [0u8; 1440];
    for span in window["spans"].as_array()? {
        let days = u8::try_from(span["days"].as_u64()?).ok()? & 127;
        let start = usize::try_from(span["start"].as_u64()?).ok()?;
        let end = usize::try_from(span["end"].as_u64()?).ok()?;
        if days == 0 || start >= end || end > week.len() {
            return None;
        }
        for mask in &mut week[start..end] {
            *mask |= days;
        }
    }
    if week == [0; 1440] || (except.is_empty() && week == [127; 1440]) {
        return None;
    }

    const PROBE_MINUTES: usize = 30;
    let offset_at = |at: Time| zone.offset_from_utc_datetime(&at.naive_utc()).fix();
    let mut at = Time::from_timestamp(now.timestamp(), 0)?;
    let limit = at.checked_add_signed(chrono::Duration::days(SEARCH_DAYS as i64))?;
    let mut initial = None;
    while at < limit {
        let offset = offset_at(at);
        let local = at.naive_utc().checked_add_offset(offset)?;
        let day = if except.contains(&local.date()) {
            0
        } else {
            1u8 << local.weekday().num_days_from_monday()
        };
        let second = local.num_seconds_from_midnight() as usize;
        let minute = second / 60;
        let active = week[minute] & day != 0;
        if *initial.get_or_insert(active) != active {
            return Some(at);
        }

        // Stop at midnight, a change of level, or the scheduler's half-hour
        // offset probe, whichever comes first. A clock jump can itself open
        // or close the window, even when no span edge exists at that time.
        let edge = (minute + 1..week.len())
            .take(PROBE_MINUTES)
            .find(|&m| (week[m] & day != 0) != active)
            .unwrap_or(week.len());
        let step = (edge * 60 - second).min(PROBE_MINUTES * 60);
        let mut next = at.checked_add_signed(chrono::Duration::seconds(step as i64))?;
        if offset_at(next) != offset {
            let mut before = at;
            while (next - before).num_seconds() > 1 {
                let mid = before + chrono::Duration::seconds((next - before).num_seconds() / 2);
                if offset_at(mid) == offset {
                    before = mid;
                } else {
                    next = mid;
                }
            }
        }
        at = next;
    }
    None
}

fn has(bits: u64, n: u32) -> bool {
    bits & (1 << n) != 0
}

/// The values of a field, as bits: a list of `*`, `N` or `N-M`, each with an optional `/STEP`.
fn field(text: &str, low: u32, high: u32) -> Option<u64> {
    let mut bits = 0;
    for item in text.split(',') {
        let (range, step) = match item.split_once('/') {
            Some((range, step)) => (range, Some(step.parse::<u32>().ok().filter(|n| *n > 0)?)),
            None => (item, None),
        };
        let (from, to) = if range == "*" {
            (low, high)
        } else if let Some((from, to)) = range.split_once('-') {
            (from.parse().ok()?, to.parse().ok()?)
        } else {
            let from = range.parse().ok()?;
            // `N/S` runs from N to the field's end.
            (from, if step.is_some() { high } else { from })
        };
        if from < low || to > high || from > to {
            return None;
        }
        let values = (from..=to).step_by(step.unwrap_or(1) as usize);
        bits |= values.fold(0, |bits, n| bits | 1 << n);
    }
    Some(bits)
}

/// A day matches either day field where both are restricted, as in Vixie cron. A local time
/// that a zone change skips does not fire, and one that it repeats fires at its first instant.
fn next_cron(expr: &str, zone: &str, now: Time) -> Option<Time> {
    let zone: Tz = zone.parse().ok()?;
    let fields: Vec<&str> = expr.split_whitespace().collect();
    let [minute, hour, day, month, weekday] = fields[..] else {
        return None;
    };
    let (minutes, hours) = (field(minute, 0, 59)?, field(hour, 0, 23)?);
    let (days, months) = (field(day, 1, 31)?, field(month, 1, 12)?);
    let weekdays = field(weekday, 0, 7)?;
    let fires = |date: NaiveDate| {
        let sunday = date.weekday().num_days_from_sunday();
        let on_day = has(days, date.day());
        // 7 is Sunday too.
        let on_weekday = has(weekdays, sunday) || (sunday == 0 && has(weekdays, 7));
        has(months, date.month())
            && match (day == "*", weekday == "*") {
                (false, false) => on_day || on_weekday,
                _ => on_day && on_weekday,
            }
    };
    let mut date = now.with_timezone(&zone).date_naive();
    for _ in 0..SEARCH_DAYS {
        if fires(date) {
            for h in (0..24).filter(|h| has(hours, *h)) {
                for m in (0..60).filter(|m| has(minutes, *m)) {
                    let local = date.and_time(NaiveTime::from_hms_opt(h, m, 0)?);
                    let at = zone.from_local_datetime(&local).earliest();
                    if let Some(at) = at.map(|at| at.to_utc()).filter(|at| *at > now) {
                        return Some(at);
                    }
                }
            }
        }
        date = date.succ_opt()?;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn due(window: &Value, at: &str) -> Option<String> {
        let rules = json!({"schedules":{"distil":{"spec":{"schedule":{"window":window}}}}});
        next(&rules, "distil", kit::clock::parse_stamp(at).unwrap()).map(utc_stamp)
    }

    #[test]
    fn window_ticks_only_when_the_union_changes() {
        let daily = |start: u16, end: u16| json!({"days":127,"start":start,"end":end});
        let overnight = json!({"tz":"UTC","spans":[daily(1320,1440),daily(0,360)]});
        let overlap = json!({"tz":"UTC","spans":[daily(60,180),daily(120,240)]});
        let weekend = json!({"tz":"UTC","spans":[{"days":96,"start":0,"end":1440}]});
        for (window, now, expected) in [
            (overnight, "20261226T230000Z", "20261227T060000Z"),
            (overlap, "20261226T013000Z", "20261226T040000Z"),
            (weekend, "20261226T120000Z", "20261228T000000Z"),
        ] {
            assert_eq!(due(&window, now).as_deref(), Some(expected), "{window}");
        }
        let mut always = json!({"tz":"UTC","spans":[daily(0,1440)]});
        assert_eq!(due(&always, "20260101T120000Z"), None);
        always["except"] = json!(["2026-1-2"]);
        for (now, expected) in [
            ("20260101T120000Z", "20260102T000000Z"),
            ("20260102T000000Z", "20260103T000000Z"),
        ] {
            assert_eq!(due(&always, now).as_deref(), Some(expected));
        }
    }

    #[test]
    fn window_ticks_follow_skipped_and_repeated_local_minutes() {
        let london = json!({"tz":"Europe/London","spans":[{"days":127,"start":90,"end":150}]});
        for (now, expected) in [
            // The clock skips the opening and lands inside the window.
            ("20260329T004500Z", "20260329T010000Z"),
            ("20260329T010000Z", "20260329T013000Z"),
            // The rollback closes the first occurrence before it opens again.
            ("20261025T001500Z", "20261025T003000Z"),
            ("20261025T003000Z", "20261025T010000Z"),
            ("20261025T010000Z", "20261025T013000Z"),
            ("20261025T013000Z", "20261025T023000Z"),
        ] {
            assert_eq!(due(&london, now).as_deref(), Some(expected), "{now}");
        }
        let skipped = json!({"tz":"Europe/London","spans":[{"days":127,"start":70,"end":80}]});
        assert_eq!(
            due(&skipped, "20260329T005959Z").as_deref(),
            Some("20260330T001000Z")
        );
    }

    #[test]
    fn one_invalid_span_invalidates_the_window() {
        for (days, start, end) in [
            (0, 0, 60),
            (128, 0, 60),
            (257, 0, 60),
            (1, -1, 60),
            (1, 60, 60),
            (1, 61, 60),
            (1, 0, 1441),
        ] {
            let window = json!({"tz":"UTC","spans":[{"days":127,"start":60,"end":120},
                {"days":days,"start":start,"end":end}]});
            assert_eq!(due(&window, "20261226T000000Z"), None, "{window}");
        }
    }

    #[test]
    fn the_next_time_of_each_form_that_has_one() {
        let next = |schedule: Value, now: &str| {
            let rules = json!({"schedules":{"distil":{"spec":{"schedule":schedule}}}});
            let now = kit::clock::parse_stamp(now).unwrap();
            next(&rules, "distil", now).map(utc_stamp)
        };
        let cron = |expr: &str, zone: &str| json!({"cron":{"expr":expr,"tz":zone}});
        let every = json!({"every":{"period":86400,"offset":7200}});
        for (schedule, now, expected) in [
            (every.clone(), "20261225T013000Z", "20261225T020000Z"),
            // The tick of this second has fired.
            (every, "20261225T020000Z", "20261226T020000Z"),
            (
                json!({"at":{"at":86400}}),
                "19700101T000000Z",
                "19700102T000000Z",
            ),
            (
                cron("0 3 * * *", "UTC"),
                "20261225T030000Z",
                "20261226T030000Z",
            ),
            (
                cron("0 3 * * *", "Europe/Berlin"),
                "20261225T013000Z",
                "20261225T020000Z",
            ),
            // Summer time begins: 02:30 is not there that day.
            (
                cron("30 2 * * *", "Europe/Berlin"),
                "20260328T120000Z",
                "20260330T003000Z",
            ),
            // It ends: 02:30 comes twice, and the first one fires.
            (
                cron("30 2 * * *", "Europe/Berlin"),
                "20261024T120000Z",
                "20261025T003000Z",
            ),
            (
                cron("*/20 5-6 * * 7", "UTC"),
                "20261225T000000Z",
                "20261227T050000Z",
            ),
            // Either day field: the 1st, or a Monday.
            (
                cron("0 0 1 * 1", "UTC"),
                "20261225T000000Z",
                "20261228T000000Z",
            ),
        ] {
            let found = next(schedule.clone(), now);
            assert_eq!(found.as_deref(), Some(expected), "{schedule}");
        }
        for offset in [2, i64::MIN] {
            let every = json!({"every":{"period":10,"offset":offset}});
            assert_eq!(
                next(every.clone(), "19700101T000000Z").unwrap(),
                "19700101T000002Z"
            );
            assert_eq!(next(every, "19700101T000002Z").unwrap(), "19700101T000012Z");
        }
        let window = json!({"window":{"tz":"UTC","except":["2026-12-27"],
            "spans":[{"days":127,"start":60,"end":120}]}});
        for (now, then) in [
            ("20261226T003000Z", "20261226T010000Z"),
            ("20261226T010000Z", "20261226T020000Z"),
            ("20261226T020000Z", "20261228T010000Z"),
        ] {
            assert_eq!(next(window.clone(), now).as_deref(), Some(then));
        }
        for schedule in [
            json!({"at":{"at":86400}}),
            json!({"window":{"tz":"UTC","spans":[]}}),
            cron("0 0 30 2 *", "UTC"),
            cron("0 24 * * *", "UTC"),
            cron("0 */0 * * *", "UTC"),
            cron("0 3 * *", "UTC"),
            cron("0 3 * * *", "Nowhere"),
            Value::Null,
        ] {
            assert_eq!(
                next(schedule.clone(), "20261225T000000Z"),
                None,
                "{schedule}"
            );
        }
    }
}
