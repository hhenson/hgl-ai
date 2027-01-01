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

fn idle(row: &Value, now: DateTime<Utc>) -> Option<Stall> {
    let host = row["host"].as_str()?;
    let since = row["idle_since"].as_str()?;
    let limit = size(&row["queue_stall_seconds"]).filter(|&seconds| seconds > 0)?;
    let limit = TimeDelta::try_seconds(i64::try_from(limit).ok()?)?;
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
    // A step start gives another `since`, and so another incident.
    let key = format!("test-queue-idle:{host}:{since}");
    Some(Stall::simple(key, None, body, summary))
}
