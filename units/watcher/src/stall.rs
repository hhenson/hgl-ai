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
        let body = with_key(body, &key);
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

    /// The stall body carrying `self.key`, matching what the ledger validates and publishes.
    pub(crate) fn body_with_key(&self) -> Value {
        with_key(self.body.clone(), &self.key)
    }
}

/// Stamp `key` onto a stall event body, leaving every other field unchanged.
pub(crate) fn with_key(mut body: Value, key: &str) -> Value {
    if let Some(map) = body.as_object_mut() {
        map.insert("key".to_owned(), Value::String(key.to_owned()));
    }
    body
}

/// The subject kind of every stall event.
pub(crate) const KIND: &str = "evt.watcher.stall";
/// The contract of every stall that the watcher writes, whatever its kind, also of one
/// that an earlier version left in the outbox.
pub(crate) const CONTRACT: &str = "evt.watcher.stall.v10";
/// The version of [`CONTRACT`].
pub(crate) const VERSION: u32 = 10;

/// The subject kind of every cleared event.
pub(crate) const CLEARED_KIND: &str = "evt.watcher.cleared";
/// The contract of every cleared event that the watcher writes.
pub(crate) const CLEARED_CONTRACT: &str = "evt.watcher.cleared.v1";
/// The version of [`CLEARED_CONTRACT`].
pub(crate) const CLEARED_VERSION: u32 = 1;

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

    #[test]
    fn with_key_adds_key_and_keeps_every_other_field_equal() {
        let old = json!({ "kind": "disk", "host": "host-a", "level": "low" });
        let stall = Stall::simple("disk:host-a".into(), None, old.clone(), "low".into());
        assert_eq!(stall.body["key"], "disk:host-a");
        let mut stripped = stall.body.clone();
        stripped.as_object_mut().unwrap().remove("key");
        assert_eq!(
            serde_json::to_vec(&stripped).unwrap(),
            serde_json::to_vec(&old).unwrap()
        );
    }
}
