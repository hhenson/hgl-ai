//! When a schedule of the rules fires next, for `bridge status`. The scheduler alone decides
//! when it does. From v2 `crates/proto/src/timer/schedule.rs` (`next_every`, `Cron`), as far as
//! a time for a person needs it.
use super::*;
use chrono::{Datelike, NaiveDate, NaiveTime, TimeZone};
use chrono_tz::Tz;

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

fn next_window(window: &Value, now: Time) -> Option<Time> {
    let zone: Tz = window["tz"].as_str()?.parse().ok()?;
    let spans = window["spans"].as_array()?;
    if spans.is_empty() {
        return None;
    }
    let mut date = now.with_timezone(&zone).date_naive();
    for _ in 0..SEARCH_DAYS {
        if !bindings::list(window, "except").contains(&json!(date.to_string())) {
            let mut next = None;
            for span in spans {
                if !has(
                    span["days"].as_u64()?,
                    date.weekday().num_days_from_monday(),
                ) {
                    continue;
                }
                for key in ["start", "end"] {
                    let minute = span[key].as_i64()?;
                    let local = date
                        .and_hms_opt(0, 0, 0)?
                        .checked_add_signed(chrono::Duration::try_minutes(minute)?)?;
                    if let Some(at) = zone.from_local_datetime(&local).earliest()
                        && at.to_utc() > now
                        && next.is_none_or(|old| at.to_utc() < old)
                    {
                        next = Some(at.to_utc());
                    }
                }
            }
            if next.is_some() {
                return next;
            }
        }
        date = date.succ_opt()?;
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
