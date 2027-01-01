//! Tests that wait on a host beside a free place while no step starts (hgl-ai#6292).
//! The tester keeps the time: a step start sets `idle_since` anew, and an empty queue or a
//! full host takes it away. Its row also carries the limit, so none is kept here.

use chrono::{DateTime, TimeDelta, Utc};
use hgl_ai_kit::clock::parse_stamp;
use serde_json::{Value, json};

use crate::disk::size;
use crate::stall::{Stall, limit_secs};

/// Produce a `test_queue_idle` stall for each `doc.tester.resources.v1` at its limit.
///
/// A tester that drains counts as any other: a hand-over that hangs is what this is to
/// show (hgl-ai#6265), and one that goes well starts a step within the limit.
pub fn check(testers: &[Value], now: DateTime<Utc>) -> Vec<Stall> {
    testers.iter().filter_map(|row| idle(row, now)).collect()
}

/// Whether the wait of the incident `key` goes on: its tester gives the same `idle_since`,
/// and the check is on. A higher limit and other or missing counts make no new wait of it,
/// so they may not clear the incident: the same wait would be reported again.
pub(crate) fn goes_on(testers: &[Value], key: &str) -> bool {
    testers
        .iter()
        .any(|row| limit(row).is_some() && incident(row).is_some_and(|k| k == key))
}

/// A step start gives another `idle_since`, and so another incident.
fn incident(row: &Value) -> Option<String> {
    let (host, since) = (row["host"].as_str()?, row["idle_since"].as_str()?);
    Some(format!("test-queue-idle:{host}:{since}"))
}

fn limit(row: &Value) -> Option<TimeDelta> {
    let seconds = size(&row["queue_stall_seconds"]).filter(|&seconds| seconds > 0)?;
    TimeDelta::try_seconds(i64::try_from(seconds).ok()?)
}

fn idle(row: &Value, now: DateTime<Utc>) -> Option<Stall> {
    let key = incident(row)?;
    let host = row["host"].as_str()?;
    let since = row["idle_since"].as_str()?;
    let limit = limit(row)?;
    let waiting = size(&row["waiting"]).filter(|&runs| runs > 0)?;
    // Without either figure nothing says that a place is free.
    let slots = size(&row["in_force"]["figures"]["slots"])?;
    let free = slots
        .checked_sub(size(&row["used"])?)
        .filter(|&places| places > 0)?;
    if now - parse_stamp(since)? < limit {
        return None;
    }
    let body = json!({
        "kind": "test_queue_idle",
        "host": host,
        "waiting": waiting,
        "free": free,
        "since": since,
        "limit": limit_secs("queue_stall_seconds", limit),
    });
    let summary = format!(
        "{waiting} test run(s) wait on {host} beside {free} free place(s), no step started since {since}"
    );
    Some(Stall::simple(key, None, body, summary))
}
