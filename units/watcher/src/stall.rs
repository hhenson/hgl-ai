//! The watcher's stall event.

use chrono::TimeDelta;
use hgl_ai_kit::About;
use serde_json::{Value, json};

/// Replace control characters and line breaks with spaces, trim, and bound to `max` chars.
pub fn single_line(s: &str, max: usize) -> String {
    let mut out = String::new();
    let mut space = false;
    for c in s.chars() {
        if c.is_control() || c.is_whitespace() {
            if !out.is_empty() {
                space = true;
            }
            continue;
        }
        if space {
            if out.chars().count() >= max {
                break;
            }
            out.push(' ');
            space = false;
        }
        if out.chars().count() >= max {
            break;
        }
        out.push(c);
    }
    out
}

/// One stall to publish (or print in `hgl-ai watcher check`).
#[derive(Debug, Clone, PartialEq)]
pub struct Stall {
    /// Stable incident key for ledger deduplication.
    pub key: String,
    /// For `not_run_wait` target `gate`: work ids named in this stall.
    pub gate_ids: Vec<String>,
    /// Optional repeat cadence while active (`disk`, `unread_inbox`, `bucket_size`).
    pub repeat_every: Option<TimeDelta>,
    /// Optional severity tag (`disk`: `"low"` / `"critical"`): a change re-reports.
    pub level_tag: Option<String>,
    /// Envelope `about` field.
    pub about: Option<About>,
    /// The stall event body.
    pub body: Value,
    /// One-line human-readable description.
    pub summary: String,
}

impl Stall {
    pub fn simple(key: String, about: Option<About>, body: Value, summary: String) -> Self {
        Self {
            key,
            gate_ids: Vec::new(),
            repeat_every: None,
            level_tag: None,
            about,
            body,
            summary,
        }
    }
}

/// Choose the version by kind, including for events recovered from the outbox.
pub(crate) fn contract(body: &Value) -> (&'static str, u32) {
    match body["kind"].as_str() {
        Some("bucket_size") => ("evt.watcher.stall.v8", 8),
        Some("turns_at_limit") => ("evt.watcher.stall.v6", 6),
        Some("reader_stopped") => ("evt.watcher.stall.v4", 4),
        _ => ("evt.watcher.stall.v2", 2),
    }
}

/// The `limit` object on a stall event body.
pub fn limit_secs(name: &str, limit: TimeDelta) -> Value {
    let secs = limit.num_seconds();
    if secs > 0 {
        json!({ "name": name, "seconds": secs })
    } else {
        limit_named(name)
    }
}

/// A `limit` object whose row is not a duration (such as `min_free_gb`).
pub fn limit_named(name: &str) -> Value {
    json!({ "name": name })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_duration_reports_the_row_without_seconds() {
        assert_eq!(
            limit_secs("ready_stalled", TimeDelta::zero()),
            json!({ "name": "ready_stalled" })
        );
    }

    #[test]
    fn single_line_collapses_controls_and_bounds_length() {
        assert_eq!(single_line("  a\nb\tc\r\nd  ", 10), "a b c d");
        assert_eq!(single_line("abcdef", 4), "abcd");
    }
}
