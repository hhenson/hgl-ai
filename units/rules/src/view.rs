//! Concise section views and redacted revision diffs for `hgl-ai rules`.
use crate::{
    dispatch_hold::Hold,
    edit, redact,
    validate::{map, rows, text},
};
use anyhow::Result;
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeSet;

/// Longest compact JSON preview of one value in human-readable diff lines.
const MAX_PREVIEW_BYTES: usize = 200;

/// Format `schedules` as concise human-readable lines.
pub fn schedules_lines(schedules: &Value) -> String {
    let lines: Vec<_> = map(schedules)
        .map(|(name, row)| {
            let spec = &row["spec"];
            let cadence = schedule_cadence(&spec["schedule"]);
            let mut parts = vec![cadence];
            if let Some(na) = spec["not_after"].as_i64() {
                parts.push(format!("not_after={na}s"));
            }
            if let Some(gr) = spec["grace"].as_i64() {
                parts.push(format!("grace={gr}s"));
            }
            let by = text(&row["by"]);
            let at = text(&row["at"]);
            if !by.is_empty() || !at.is_empty() {
                parts.push(format!("(by {by} at {at})"));
            }
            format!("{name}: {}", parts.join(" "))
        })
        .collect();
    if lines.is_empty() {
        return "no schedules".into();
    }
    lines.join("\n")
}

fn str_field<'a>(m: &'a serde_json::Map<String, Value>, k: &str) -> &'a str {
    m.get(k).and_then(Value::as_str).unwrap_or_default()
}

fn schedule_cadence(schedule: &Value) -> String {
    if let Some(every) = schedule.get("every").and_then(Value::as_object) {
        let period = every.get("period").and_then(Value::as_i64).unwrap_or(0);
        let offset = every.get("offset").and_then(Value::as_i64).unwrap_or(0);
        return match offset.cmp(&0) {
            std::cmp::Ordering::Equal => format!("every {period}s"),
            std::cmp::Ordering::Greater => format!("every {period}s+{offset}s"),
            std::cmp::Ordering::Less => format!("every {period}s{offset}s"),
        };
    }
    if let Some(cron) = schedule.get("cron").and_then(Value::as_object) {
        let expr = str_field(cron, "expr");
        let tz = str_field(cron, "tz");
        return format!("cron \"{expr}\" ({tz})");
    }
    if let Some(at) = schedule.get("at").and_then(Value::as_object) {
        let ts = at.get("at").and_then(Value::as_i64).unwrap_or(0);
        return format!("at {ts}");
    }
    if let Some(window) = schedule.get("window").and_then(Value::as_object) {
        let tz = str_field(window, "tz");
        let spans = window.get("spans").map_or(0, |v| rows(v).count());
        let span_word = if spans == 1 { "span" } else { "spans" };
        let except = window.get("except").map_or(0, |v| rows(v).count());
        return if except > 0 {
            format!("window {tz} ({spans} {span_word}, {except} except)")
        } else {
            format!("window {tz} ({spans} {span_word})")
        };
    }
    compact_preview(schedule, MAX_PREVIEW_BYTES)
}

/// Format `screen_rules` as concise human-readable lines.
pub fn screen_lines(rules: &Value) -> String {
    let lines: Vec<_> = map(rules)
        .map(|(id, row)| {
            let status = if let Some(retired) = row["retired_at"].as_str() {
                format!("retired {retired}")
            } else if row["mode"].as_str() == Some("act") {
                match row["act_thread"].as_str() {
                    Some(thread) => format!("act {thread}"),
                    None => "act".into(),
                }
            } else {
                match row["shadow_reason"].as_str() {
                    Some(reason) => format!("shadow: {reason}"),
                    None => "shadow".into(),
                }
            };
            let action = text(&row["action"]);
            let kinds: Vec<_> = rows(&row["kinds"]).map(text).collect();
            let roles: Vec<_> = rows(&row["roles"]).map(text).collect();
            let expires = text(&row["expires"]);
            let when = text(&row["when"]);
            format!(
                "{id} [{status}] {action} ({}; {}) expires {expires}: {when}",
                kinds.join(", "),
                roles.join(", ")
            )
        })
        .collect();
    if lines.is_empty() {
        return "no screen rules".into();
    }
    lines.join("\n")
}

/// Format `mix` rows in configured order.
pub fn mix_lines(mix: &Value) -> String {
    let lines: Vec<_> = rows(mix)
        .map(|row| {
            let role = text(&row["role"]);
            let class = text(&row["class"]);
            let offers: Vec<_> = rows(&row["models"])
                .map(|offer| {
                    let model = text(&offer["model"]);
                    let accounts: Vec<_> = rows(&offer["accounts"]).map(text).collect();
                    let accounts = accounts.join(", ");
                    match offer["effort"].as_str() {
                        Some(effort) => format!("{model}@{effort} [{accounts}]"),
                        None => format!("{model} [{accounts}]"),
                    }
                })
                .collect();
            let offers = offers.join(", ");
            format!("{role}/{class}: {offers}")
        })
        .collect();
    if lines.is_empty() {
        return "no mix rows".into();
    }
    lines.join("\n")
}

/// Format `repos` in configured order.
pub fn repos_lines(repos: &Value) -> String {
    let lines: Vec<_> = rows(repos).map(text).collect();
    if lines.is_empty() {
        return "no repositories".into();
    }
    lines.join("\n")
}

/// Format `stall_limits` sorted by key.
pub fn limits_lines(limits: &Value) -> String {
    let lines: Vec<_> = map(limits)
        .map(|(name, value)| match value.as_str() {
            Some(s) => format!("{name}: {s}"),
            None => format!("{name}: {value}"),
        })
        .collect();
    if lines.is_empty() {
        return "no stall limits".into();
    }
    lines.join("\n")
}

/// Format `deputy` as concise human-readable lines.
pub fn deputy_lines(deputy: &Value) -> String {
    if !deputy.is_object() {
        return "no deputy".into();
    }
    let name = deputy["name"].as_str().unwrap_or("deputy");
    let host = text(&deputy["host"]);
    let default = text(&deputy["default"]);
    let mut lines = vec![format!("{name} on {host} (default {default})")];
    for (label, offer) in map(&deputy["models"]) {
        let model = text(&offer["model"]);
        let accounts: Vec<_> = rows(&offer["accounts"]).map(text).collect();
        let accounts = accounts.join(", ");
        let line = match offer["effort"].as_str() {
            Some(effort) => format!("  {label}: {model}@{effort} [{accounts}]"),
            None => format!("  {label}: {model} [{accounts}]"),
        };
        lines.push(line);
    }
    let limits: Vec<_> = map(&deputy["limits"])
        .map(|(act, count)| format!("{act}={count}"))
        .collect();
    if !limits.is_empty() {
        lines.push(format!("  limits: {}", limits.join(", ")));
    }
    if deputy["decisions_issue"].is_object() {
        let repo = text(&deputy["decisions_issue"]["repo"]);
        let issue = &deputy["decisions_issue"]["issue"];
        lines.push(format!("  decisions_issue: {repo}#{issue}"));
    }
    lines.join("\n")
}

/// Format `dispatch_hold` holds using [`Hold::describe`].
pub fn holds_lines(document: &Value) -> Result<String> {
    let hs = edit::holds(document)?;
    if hs.holds.is_empty() {
        return Ok("no dispatch hold".into());
    }
    let lines: Vec<_> = hs.holds.iter().map(Hold::describe).collect();
    Ok(lines.join("\n"))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Entry {
    pub key: String,
    pub value: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Change {
    pub key: String,
    pub from: Value,
    pub to: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Diff {
    pub from: u64,
    pub to: u64,
    pub added: Vec<Entry>,
    pub removed: Vec<Entry>,
    pub changed: Vec<Change>,
}

impl Diff {
    /// Compute added, removed, and changed keys between two rule documents, with sensitive
    /// values redacted in the resulting entries.
    pub fn between(from: u64, from_doc: &Value, to: u64, to_doc: &Value) -> Self {
        let mut diff = Self {
            from,
            to,
            added: Vec::new(),
            removed: Vec::new(),
            changed: Vec::new(),
        };
        diff.collect("", from_doc, to_doc);
        diff
    }

    fn collect(&mut self, prefix: &str, from: &Value, to: &Value) {
        if from == to {
            return;
        }
        if let (Some(from_map), Some(to_map)) = (from.as_object(), to.as_object()) {
            let keys: BTreeSet<&str> = from_map
                .keys()
                .chain(to_map.keys())
                .map(String::as_str)
                .collect();
            for key in keys {
                let path = if prefix.is_empty() {
                    key.to_owned()
                } else {
                    format!("{prefix}.{key}")
                };
                match (from_map.get(key), to_map.get(key)) {
                    (None, Some(v)) => {
                        let key = path;
                        let value = redact::field_value(&key, v);
                        self.added.push(Entry { key, value });
                    }
                    (Some(v), None) => {
                        let key = path;
                        let value = redact::field_value(&key, v);
                        self.removed.push(Entry { key, value });
                    }
                    (Some(a), Some(b)) if a != b => {
                        if a.is_object() && b.is_object() {
                            self.collect(&path, a, b);
                        } else {
                            let key = path;
                            let from = redact::field_value(&key, a);
                            let to = redact::field_value(&key, b);
                            self.changed.push(Change { key, from, to });
                        }
                    }
                    _ => {}
                }
            }
            return;
        }
        let key = prefix.to_owned();
        let from = redact::field_value(&key, from);
        let to = redact::field_value(&key, to);
        self.changed.push(Change { key, from, to });
    }

    /// Format the diff as concise human-readable lines.
    pub fn render(&self) -> String {
        if self.added.is_empty() && self.removed.is_empty() && self.changed.is_empty() {
            return format!(
                "no differences between revision {} and revision {}",
                self.from, self.to
            );
        }
        let mut lines = vec![format!("revision {} -> {}", self.from, self.to)];
        for entry in &self.added {
            let preview = compact_preview(&entry.value, MAX_PREVIEW_BYTES);
            lines.push(format!("+ {}: {preview}", entry.key));
        }
        for entry in &self.removed {
            let preview = compact_preview(&entry.value, MAX_PREVIEW_BYTES);
            lines.push(format!("- {}: {preview}", entry.key));
        }
        for change in &self.changed {
            let from = compact_preview(&change.from, MAX_PREVIEW_BYTES);
            let to = compact_preview(&change.to, MAX_PREVIEW_BYTES);
            lines.push(format!("~ {}: {from} -> {to}", change.key));
        }
        lines.join("\n")
    }
}

fn compact_preview(value: &Value, max_bytes: usize) -> String {
    let mut s = serde_json::to_string(value)
        .unwrap_or_default()
        .replace('\u{2028}', r"\u2028")
        .replace('\u{2029}', r"\u2029");
    if s.len() > max_bytes {
        let suffix = if max_bytes >= 3 { "…" } else { "" };
        let mut end = max_bytes - suffix.len();
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
        s.push_str(suffix);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn diff_lists_added_removed_and_changed_keys_with_redaction() {
        let home = ["/", "home", "/alice/.ssh/id_ed25519"].concat();
        let a = json!({
            "tasks_in_hand": 2,
            "stall_limits": {"turn_timeout": "2h", "min_free_gb": 200},
            "ways": {
                "keep": {"text": "token=same1234", "roles": ["all"]},
                "old": {"text": format!("read {home}"), "roles": ["deputy"]},
                "edit": {"text": "token=oldsecret", "roles": ["all"]}
            },
            "extra": {"api_key": "first-secret"}
        });
        let b = json!({
            "stall_limits": {"turn_timeout": "3h", "min_free_gb": 200},
            "repos": ["hgl-ai"],
            "ways": {
                "keep": {"text": "token=same1234", "roles": ["all"]},
                "edit": {"text": "token=newsecret", "roles": ["all"]},
                "new": {"text": "github_pat_1234567890abcdef", "roles": ["all"]}
            },
            "extra": {"api_key": "second-secret"}
        });
        let diff = Diff::between(1, &a, 2, &b);
        assert_eq!(
            diff.added,
            vec![
                Entry {
                    key: "repos".into(),
                    value: json!(["hgl-ai"]),
                },
                Entry {
                    key: "ways.new".into(),
                    value: json!({"text": "[redacted]", "roles": ["all"]}),
                },
            ]
        );
        assert_eq!(
            diff.removed,
            vec![
                Entry {
                    key: "tasks_in_hand".into(),
                    value: json!(2),
                },
                Entry {
                    key: "ways.old".into(),
                    value: json!({"text": "read [redacted]", "roles": ["deputy"]}),
                },
            ]
        );
        assert_eq!(
            diff.changed,
            vec![
                Change {
                    key: "extra.api_key".into(),
                    from: json!("[redacted]"),
                    to: json!("[redacted]"),
                },
                Change {
                    key: "stall_limits.turn_timeout".into(),
                    from: json!("2h"),
                    to: json!("3h"),
                },
                Change {
                    key: "ways.edit.text".into(),
                    from: json!("[redacted]"),
                    to: json!("[redacted]"),
                },
            ]
        );
        let rendered = diff.render();
        assert!(!rendered.contains("oldsecret"), "{rendered}");
        assert!(!rendered.contains("newsecret"), "{rendered}");
        assert!(!rendered.contains("first-secret"), "{rendered}");
        assert!(!rendered.contains("second-secret"), "{rendered}");
        assert!(!rendered.contains("github_pat_"), "{rendered}");
        assert!(!rendered.contains("alice"), "{rendered}");
        assert!(rendered.starts_with("revision 1 -> 2\n"), "{rendered}");
        assert!(
            rendered.contains("~ stall_limits.turn_timeout: \"2h\" -> \"3h\""),
            "{rendered}"
        );
    }

    #[test]
    fn identical_documents_produce_an_empty_diff() {
        let doc = json!({"tasks_in_hand": 4, "repos": ["hgl-ai"]});
        let diff = Diff::between(3, &doc, 5, &doc);
        assert!(diff.added.is_empty());
        assert!(diff.removed.is_empty());
        assert!(diff.changed.is_empty());
        assert_eq!(
            diff.render(),
            "no differences between revision 3 and revision 5"
        );
    }

    #[test]
    fn schedule_cadence_formats_all_variants() {
        let schedules = json!({
            "a": {
                "name": "a",
                "spec": {"schedule": {"every": {"period": 300, "offset": 0}}, "not_after": 300, "grace": 60},
                "by": "op",
                "at": "20261206T120000Z"
            },
            "b": {
                "name": "b",
                "spec": {"schedule": {"every": {"period": 300, "offset": 30}}, "not_after": 300, "grace": 60},
                "by": "op",
                "at": "20261206T120000Z"
            },
            "c": {
                "name": "c",
                "spec": {"schedule": {"cron": {"expr": "0 2 * * *", "tz": "UTC"}}, "not_after": 3600, "grace": 7200},
                "by": "owner",
                "at": "20261206T120000Z"
            },
            "d": {
                "name": "d",
                "spec": {"schedule": {"at": {"at": 1700000000}}, "not_after": 60, "grace": 0},
                "by": "op",
                "at": "20261206T120000Z"
            },
            "e": {
                "name": "e",
                "spec": {
                    "schedule": {
                        "window": {
                            "tz": "UTC",
                            "spans": [{"days": 31, "start": 540, "end": 1020}],
                            "except": ["2026-12-25"]
                        }
                    },
                    "not_after": 60,
                    "grace": 60
                },
                "by": "op",
                "at": "20261206T120000Z"
            }
        });
        let rendered = schedules_lines(&schedules);
        let lines: Vec<_> = rendered.lines().collect();
        assert_eq!(
            lines,
            [
                "a: every 300s not_after=300s grace=60s (by op at 20261206T120000Z)",
                "b: every 300s+30s not_after=300s grace=60s (by op at 20261206T120000Z)",
                "c: cron \"0 2 * * *\" (UTC) not_after=3600s grace=7200s (by owner at 20261206T120000Z)",
                "d: at 1700000000 not_after=60s grace=0s (by op at 20261206T120000Z)",
                "e: window UTC (1 span, 1 except) not_after=60s grace=60s (by op at 20261206T120000Z)",
            ]
        );
    }

    #[test]
    fn long_preview_is_bounded_on_a_char_boundary() {
        let long = json!("é".repeat(120));
        let preview = compact_preview(&long, 20);
        assert!(preview.len() <= 20, "{}", preview.len());
        assert!(preview.ends_with('…'), "{preview}");
    }
}
