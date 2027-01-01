//! Concise section views and redacted revision diffs for `hgl-ai rules`.
use crate::{
    Seat,
    dispatch_hold::{Hold, MAX_BY},
    edit, redact,
    validate::{map, rows, text},
};
use anyhow::Result;
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeSet;

/// Longest compact JSON preview of one value in human-readable diff lines.
pub(crate) const MAX_PREVIEW_BYTES: usize = 200;

/// Most keys that one line of the log names. A revert can change every section.
const MAX_LOG_KEYS: usize = 8;

fn esc_text(v: &Value) -> String {
    redact::escape(text(v))
}

fn esc_seat(seat: &Seat) -> String {
    redact::escape(seat.as_str())
}

fn scalar_text(v: &Value, preview: usize) -> String {
    match v.as_str() {
        Some(s) => redact::escape(s),
        None => compact_preview(v, preview),
    }
}

/// Format `schedules` as concise human-readable lines.
pub fn schedules_lines(schedules: &Value, preview: usize) -> String {
    let lines: Vec<_> = map(schedules)
        .map(|(name, row)| {
            let name = redact::escape(name);
            let spec = &row["spec"];
            let cadence = schedule_cadence(&spec["schedule"], preview);
            let mut parts = vec![cadence];
            if let Some(na) = spec["not_after"].as_i64() {
                parts.push(format!("not_after={na}s"));
            }
            if let Some(gr) = spec["grace"].as_i64() {
                parts.push(format!("grace={gr}s"));
            }
            let by = esc_text(&row["by"]);
            let at = esc_text(&row["at"]);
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

fn schedule_cadence(schedule: &Value, preview: usize) -> String {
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
        let expr = redact::escape(str_field(cron, "expr"));
        let tz = redact::escape(str_field(cron, "tz"));
        return format!("cron \"{expr}\" ({tz})");
    }
    if let Some(at) = schedule.get("at").and_then(Value::as_object) {
        let ts = at.get("at").and_then(Value::as_i64).unwrap_or(0);
        return format!("at {ts}");
    }
    if let Some(window) = schedule.get("window").and_then(Value::as_object) {
        let tz = redact::escape(str_field(window, "tz"));
        let spans = window.get("spans").map_or(0, |v| rows(v).count());
        let span_word = if spans == 1 { "span" } else { "spans" };
        let except = window.get("except").map_or(0, |v| rows(v).count());
        return if except > 0 {
            format!("window {tz} ({spans} {span_word}, {except} except)")
        } else {
            format!("window {tz} ({spans} {span_word})")
        };
    }
    compact_preview(schedule, preview)
}

/// Format `screen_rules` as concise human-readable lines.
pub fn screen_lines(rules: &Value) -> String {
    let lines: Vec<_> = map(rules)
        .map(|(id, row)| {
            let id = redact::escape(id);
            let status = if let Some(retired) = row["retired_at"].as_str() {
                format!("retired {}", redact::escape(retired))
            } else if row["mode"].as_str() == Some("act") {
                match row["act_thread"].as_str() {
                    Some(thread) => format!("act {}", redact::escape(thread)),
                    None => "act".into(),
                }
            } else {
                match row["shadow_reason"].as_str() {
                    Some(reason) => format!("shadow: {}", redact::escape(reason)),
                    None => "shadow".into(),
                }
            };
            let action = esc_text(&row["action"]);
            let kinds: Vec<_> = rows(&row["kinds"]).map(esc_text).collect();
            let roles: Vec<_> = rows(&row["roles"]).map(esc_text).collect();
            let expires = esc_text(&row["expires"]);
            let when = esc_text(&row["when"]);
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
            let role = esc_text(&row["role"]);
            let class = esc_text(&row["class"]);
            let offers: Vec<_> = rows(&row["models"])
                .map(|offer| {
                    let model = esc_text(&offer["model"]);
                    let accounts: Vec<_> = rows(&offer["accounts"]).map(esc_text).collect();
                    let accounts = accounts.join(", ");
                    match offer["effort"].as_str() {
                        Some(effort) => {
                            let effort = redact::escape(effort);
                            format!("{model}@{effort} [{accounts}]")
                        }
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
    let lines: Vec<_> = rows(repos).map(esc_text).collect();
    if lines.is_empty() {
        return "no repositories".into();
    }
    lines.join("\n")
}

/// Format `stall_limits` sorted by key.
pub fn limits_lines(limits: &Value, preview: usize) -> String {
    let lines: Vec<_> = map(limits)
        .map(|(name, value)| format!("{}: {}", redact::escape(name), scalar_text(value, preview)))
        .collect();
    if lines.is_empty() {
        return "no stall limits".into();
    }
    lines.join("\n")
}

/// Format `deputy` as concise human-readable lines.
pub fn deputy_lines(deputy: &Value, preview: usize) -> String {
    if !deputy.is_object() {
        return "no deputy".into();
    }
    let name = redact::escape(deputy["name"].as_str().unwrap_or("deputy"));
    let host = esc_text(&deputy["host"]);
    let default = esc_text(&deputy["default"]);
    let mut lines = vec![format!("{name} on {host} (default {default})")];
    for (label, offer) in map(&deputy["models"]) {
        let label = redact::escape(label);
        let model = esc_text(&offer["model"]);
        let accounts: Vec<_> = rows(&offer["accounts"]).map(esc_text).collect();
        let accounts = accounts.join(", ");
        let line = match offer["effort"].as_str() {
            Some(effort) => {
                let effort = redact::escape(effort);
                format!("  {label}: {model}@{effort} [{accounts}]")
            }
            None => format!("  {label}: {model} [{accounts}]"),
        };
        lines.push(line);
    }
    let limits: Vec<_> = map(&deputy["limits"])
        .map(|(act, count)| format!("{}={}", redact::escape(act), scalar_text(count, preview)))
        .collect();
    if !limits.is_empty() {
        lines.push(format!("  limits: {}", limits.join(", ")));
    }
    if deputy["decisions_issue"].is_object() {
        let repo = esc_text(&deputy["decisions_issue"]["repo"]);
        let issue = scalar_text(&deputy["decisions_issue"]["issue"], preview);
        lines.push(format!("  decisions_issue: {repo}#{issue}"));
    }
    lines.join("\n")
}

/// Format `dispatch_hold` holds, distinguishing restart holds (which include the controller and
/// deputy) from ordinary host/fleet holds (which exempt both).
pub fn holds_lines(document: &Value, preview: usize) -> Result<String> {
    let hs = edit::holds(document)?;
    if hs.holds.is_empty() {
        return Ok("no dispatch hold".into());
    }
    let lines: Vec<_> = hs
        .holds
        .iter()
        .map(|hold| describe_hold(hold, preview))
        .collect();
    Ok(lines.join("\n"))
}

fn describe_hold(hold: &Hold, preview: usize) -> String {
    let restart = hold.restart == Some(true);
    let mut s = format!("#{}", hold.id);
    if !restart && let Some(covers) = &hold.covers {
        s.push(' ');
        s.push_str(&compact_preview(covers, preview));
    } else {
        let host = hold.host.as_deref().map(redact::escape);
        let scope = match (host.as_deref(), hold.seats.is_empty(), restart) {
            (None, true, true) => "every seat (restart, including controller and deputy)".into(),
            (Some(h), true, true) => {
                format!("every seat on {h} (restart, including controller and deputy)")
            }
            (None, true, false) => "every seat (except controller and deputy)".into(),
            (Some(h), true, false) => format!("every seat on {h} (except controller and deputy)"),
            (h, false, _) => {
                let names: Vec<_> = hold.seats.iter().map(esc_seat).collect();
                let mut scope = format!("seats {}", names.join(" "));
                if let Some(h) = h {
                    scope.push_str(&format!(" on {h}"));
                }
                if restart {
                    scope.push_str(" (restart)");
                }
                scope
            }
        };
        s.push(' ');
        s.push_str(&scope);
    }
    if let Some(until) = &hold.until {
        s.push_str(&format!(" until {}", redact::escape(until)));
    }
    format!(
        "{s}: {} (by {} at {})",
        redact::escape(&hold.reason),
        redact::escape(&hold.by),
        redact::escape(&hold.at)
    )
}

/// Format change events in the given order, one line per revision.
pub fn log_lines(events: &[Value], filtered: bool, document: &Value) -> String {
    if events.is_empty() {
        return if filtered {
            "no matching rules changes".into()
        } else {
            "no rules changes".into()
        };
    }
    let max_keys = crate::operating::count(document, "max_log_keys", MAX_LOG_KEYS);
    let preview = preview_bytes(document);
    let lines: Vec<_> = events
        .iter()
        .map(|event| log_line(event, max_keys, preview))
        .collect();
    lines.join("\n")
}

fn log_line(event: &Value, max_keys: usize, preview: usize) -> String {
    let revision = scalar_text(&event["revision"], MAX_PREVIEW_BYTES);
    let stamp = esc_text(&event["stamp"]);
    // The contract permits older events without by.
    let by = redact::single_line(event["by"].as_str().unwrap_or("-"), MAX_BY);
    let count = rows(&event["keys"]).count();
    let mut keys: Vec<_> = rows(&event["keys"])
        .take(max_keys)
        .map(|k| redact::single_line(text(k), preview))
        .collect();
    if count > max_keys {
        keys.push(format!("+{} more", count - max_keys));
    }
    let reason = redact::single_line(text(&event["reason"]), preview);
    let keys = keys.join(", ");
    format!("r{revision} {stamp} by {by} [{keys}]: {reason}")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Entry {
    pub key: String,
    pub path: Vec<String>,
    pub value: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Change {
    pub key: String,
    pub path: Vec<String>,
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

fn format_key(path: &[String]) -> String {
    path.iter()
        .map(|s| s.replace('\\', r"\\").replace('.', r"\."))
        .collect::<Vec<_>>()
        .join(".")
}

fn render_key(path: &[String]) -> String {
    path.iter()
        .map(|s| redact::escape(s).replace('.', r"\."))
        .collect::<Vec<_>>()
        .join(".")
}

impl Diff {
    /// Compute added, removed, and changed keys between two rule documents, with sensitive
    /// keys and values redacted in the resulting entries.
    pub fn between(from: u64, from_doc: &Value, to: u64, to_doc: &Value) -> Self {
        let mut diff = Self {
            from,
            to,
            added: Vec::new(),
            removed: Vec::new(),
            changed: Vec::new(),
        };
        let mut raw_prefix = Vec::new();
        let mut shown_prefix = Vec::new();
        diff.collect(&mut raw_prefix, &mut shown_prefix, from_doc, to_doc);
        diff
    }

    fn collect<'a>(
        &mut self,
        raw_prefix: &mut Vec<&'a str>,
        shown_prefix: &mut Vec<String>,
        from: &'a Value,
        to: &'a Value,
    ) {
        if from == to {
            return;
        }
        if let (Some(from_map), Some(to_map)) = (from.as_object(), to.as_object()) {
            let keys: BTreeSet<&'a str> = from_map
                .keys()
                .chain(to_map.keys())
                .map(String::as_str)
                .collect();
            let names = redact::distinct_keys(keys.iter().copied());
            for key in keys {
                raw_prefix.push(key);
                shown_prefix.push(names[key].clone());
                match (from_map.get(key), to_map.get(key)) {
                    (None, Some(v)) => {
                        let path = shown_prefix.clone();
                        let key = format_key(&path);
                        let value = redact::field_value(raw_prefix, v);
                        self.added.push(Entry { key, path, value });
                    }
                    (Some(v), None) => {
                        let path = shown_prefix.clone();
                        let key = format_key(&path);
                        let value = redact::field_value(raw_prefix, v);
                        self.removed.push(Entry { key, path, value });
                    }
                    (Some(a), Some(b)) if a != b => {
                        if a.is_object() && b.is_object() {
                            self.collect(raw_prefix, shown_prefix, a, b);
                        } else {
                            let path = shown_prefix.clone();
                            let key = format_key(&path);
                            let from = redact::field_value(raw_prefix, a);
                            let to = redact::field_value(raw_prefix, b);
                            self.changed.push(Change {
                                key,
                                path,
                                from,
                                to,
                            });
                        }
                    }
                    _ => {}
                }
                shown_prefix.pop();
                raw_prefix.pop();
            }
            return;
        }
        let path = shown_prefix.clone();
        let key = format_key(&path);
        let from = redact::field_value(raw_prefix, from);
        let to = redact::field_value(raw_prefix, to);
        self.changed.push(Change {
            key,
            path,
            from,
            to,
        });
    }

    /// Format the diff as concise human-readable lines.
    pub fn render(&self, preview_bytes: usize) -> String {
        if self.added.is_empty() && self.removed.is_empty() && self.changed.is_empty() {
            return format!(
                "no differences between revision {} and revision {}",
                self.from, self.to
            );
        }
        let mut lines = vec![format!("revision {} -> {}", self.from, self.to)];
        for entry in &self.added {
            let key = render_key(&entry.path);
            let preview = compact_preview(&entry.value, preview_bytes);
            lines.push(format!("+ {key}: {preview}"));
        }
        for entry in &self.removed {
            let key = render_key(&entry.path);
            let preview = compact_preview(&entry.value, preview_bytes);
            lines.push(format!("- {key}: {preview}"));
        }
        for change in &self.changed {
            let key = render_key(&change.path);
            let from = compact_preview(&change.from, preview_bytes);
            let to = compact_preview(&change.to, preview_bytes);
            lines.push(format!("~ {key}: {from} -> {to}"));
        }
        lines.join("\n")
    }
}

pub(crate) fn preview_bytes(doc: &Value) -> usize {
    crate::operating::count(doc, "max_preview_bytes", MAX_PREVIEW_BYTES).min(MAX_PREVIEW_BYTES)
}

fn compact_preview(value: &Value, max_bytes: usize) -> String {
    let mut s = redact::escape_unplain(&serde_json::to_string(value).unwrap_or_default());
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
                "new": {"text": "github_pat_1234567890abcdef", "roles": ["all"]},
                "github_pat_9876543210fedcba": {"text": "keep", "roles": ["all"]}
            },
            "extra": {"api_key": "second-secret"}
        });
        let diff = Diff::between(1, &a, 2, &b);
        assert_eq!(
            diff.added,
            vec![
                Entry {
                    key: "repos".into(),
                    path: vec!["repos".into()],
                    value: json!(["hgl-ai"]),
                },
                Entry {
                    key: "ways.[redacted]".into(),
                    path: vec!["ways".into(), "[redacted]".into()],
                    value: json!({"text": "keep", "roles": ["all"]}),
                },
                Entry {
                    key: "ways.new".into(),
                    path: vec!["ways".into(), "new".into()],
                    value: json!({"text": "[redacted]", "roles": ["all"]}),
                },
            ]
        );
        assert_eq!(
            diff.removed,
            vec![
                Entry {
                    key: "tasks_in_hand".into(),
                    path: vec!["tasks_in_hand".into()],
                    value: json!(2),
                },
                Entry {
                    key: "ways.old".into(),
                    path: vec!["ways".into(), "old".into()],
                    value: json!({"text": "read [redacted]", "roles": ["deputy"]}),
                },
            ]
        );
        assert_eq!(
            diff.changed,
            vec![
                Change {
                    key: "extra.api_key".into(),
                    path: vec!["extra".into(), "api_key".into()],
                    from: json!("[redacted]"),
                    to: json!("[redacted]"),
                },
                Change {
                    key: "stall_limits.turn_timeout".into(),
                    path: vec!["stall_limits".into(), "turn_timeout".into()],
                    from: json!("2h"),
                    to: json!("3h"),
                },
                Change {
                    key: "ways.edit.text".into(),
                    path: vec!["ways".into(), "edit".into(), "text".into()],
                    from: json!("[redacted]"),
                    to: json!("[redacted]"),
                },
            ]
        );
        let rendered = diff.render(MAX_PREVIEW_BYTES);
        for leak in [
            "oldsecret",
            "newsecret",
            "first-secret",
            "second-secret",
            "github_pat_",
            "alice",
        ] {
            assert!(!rendered.contains(leak), "leaked {leak}: {rendered}");
        }
        assert!(rendered.starts_with("revision 1 -> 2\n"), "{rendered}");
        assert!(
            rendered.contains("~ stall_limits.turn_timeout: \"2h\" -> \"3h\""),
            "{rendered}"
        );

        // Adding a whole section also redacts nested sensitive map keys.
        let added_whole = Diff::between(
            1,
            &json!({}),
            2,
            &json!({
                "ways": {
                    "github_pat_9876543210fedcba": {"text": "keep", "roles": ["all"]}
                }
            }),
        );
        assert_eq!(
            added_whole.added,
            vec![Entry {
                key: "ways".into(),
                path: vec!["ways".into()],
                value: json!({"[redacted]": {"text": "keep", "roles": ["all"]}}),
            }]
        );
        assert!(
            !added_whole
                .render(MAX_PREVIEW_BYTES)
                .contains("github_pat_")
        );
    }

    #[test]
    fn diff_disambiguates_colliding_redacted_sibling_keys() {
        let a = json!({
            "ways": {
                "keep": {"text": "keep", "roles": ["all"]}
            }
        });
        let b = json!({
            "ways": {
                "keep": {"text": "keep", "roles": ["all"]},
                "token=alpha": {"text": "same", "roles": ["all"]},
                "token=beta": {"text": "same", "roles": ["all"]}
            }
        });
        let added = Diff::between(1, &a, 2, &b);
        assert_eq!(
            added.added,
            vec![
                Entry {
                    key: "ways.[redacted]".into(),
                    path: vec!["ways".into(), "[redacted]".into()],
                    value: json!({"text": "same", "roles": ["all"]}),
                },
                Entry {
                    key: "ways.[redacted]#2".into(),
                    path: vec!["ways".into(), "[redacted]#2".into()],
                    value: json!({"text": "same", "roles": ["all"]}),
                },
            ]
        );
        let rendered = added.render(MAX_PREVIEW_BYTES);
        assert!(rendered.contains("+ ways.[redacted]: "), "{rendered}");
        assert!(rendered.contains("+ ways.[redacted]#2: "), "{rendered}");
        assert!(!rendered.contains("alpha"), "{rendered}");
        assert!(!rendered.contains("beta"), "{rendered}");

        // Multiple nested changes under each sibling keep that sibling's masked name.
        let c = json!({
            "ways": {
                "keep": {"text": "keep", "roles": ["all"]},
                "token=alpha": {"text": "changed-a", "roles": ["deputy"]},
                "token=beta": {"text": "changed-b", "roles": ["all"]}
            }
        });
        let edited = Diff::between(2, &b, 3, &c);
        assert_eq!(
            edited.changed,
            vec![
                Change {
                    key: "ways.[redacted].roles".into(),
                    path: vec!["ways".into(), "[redacted]".into(), "roles".into()],
                    from: json!(["all"]),
                    to: json!(["deputy"]),
                },
                Change {
                    key: "ways.[redacted].text".into(),
                    path: vec!["ways".into(), "[redacted]".into(), "text".into()],
                    from: json!("same"),
                    to: json!("changed-a"),
                },
                Change {
                    key: "ways.[redacted]#2.text".into(),
                    path: vec!["ways".into(), "[redacted]#2".into(), "text".into()],
                    from: json!("same"),
                    to: json!("changed-b"),
                },
            ]
        );
    }

    #[test]
    fn diff_preserves_segments_and_escapes_literal_dots() {
        let a = json!({
            "ways": {
                "a": {"text": "old", "roles": ["all"]},
                "a.text": {"text": "dotted", "roles": ["all"]}
            }
        });
        let b = json!({
            "ways": {
                "a": {"text": "new", "roles": ["all"]}
            }
        });
        let diff = Diff::between(1, &a, 2, &b);
        assert_eq!(
            diff.changed,
            vec![Change {
                key: "ways.a.text".into(),
                path: vec!["ways".into(), "a".into(), "text".into()],
                from: json!("old"),
                to: json!("new"),
            }]
        );
        assert_eq!(
            diff.removed,
            vec![Entry {
                key: r"ways.a\.text".into(),
                path: vec!["ways".into(), "a.text".into()],
                value: json!({"text": "dotted", "roles": ["all"]}),
            }]
        );
        let rendered = diff.render(MAX_PREVIEW_BYTES);
        assert!(rendered.contains(r"- ways.a\.text: "), "{rendered}");
        assert!(
            rendered.contains("~ ways.a.text: \"old\" -> \"new\""),
            "{rendered}"
        );
    }

    #[test]
    fn section_views_escape_terminal_control_sequences() {
        let rules = json!({
            "r1": {
                "id": "r1",
                "kinds": ["note"],
                "roles": ["implementor"],
                "when": "clear \x1b[2J screen",
                "action": "close",
                "cites": "hgl-ai#1",
                "expires": "20300101T000000Z",
                "shadow_reason": "why \x1b[31mred"
            }
        });
        let rendered = screen_lines(&rules);
        assert!(!rendered.contains('\x1b'), "{rendered:?}");
        assert!(rendered.contains(r"\u{1b}[2J"), "{rendered}");
        assert!(rendered.contains(r"\u{1b}[31mred"), "{rendered}");

        let deputy = json!({
            "host": "host-a",
            "models": {
                "bad\x1b[2J": {"model": "m", "accounts": ["a"]}
            },
            "default": "quick",
            "limits": {"task\x1b[2J": 1}
        });
        let rendered = deputy_lines(&deputy, MAX_PREVIEW_BYTES);
        assert!(!rendered.contains('\x1b'), "{rendered:?}");
        assert!(rendered.contains(r"bad\u{1b}[2J"), "{rendered}");
        assert!(rendered.contains(r"task\u{1b}[2J=1"), "{rendered}");

        let diff = Diff::between(
            1,
            &json!({}),
            2,
            &json!({"deputy": {"models": {"bad\x1b[2J": "csi \u{9b}2J"}}}),
        );
        let rendered = diff.render(MAX_PREVIEW_BYTES);
        assert!(!rendered.contains('\x1b'), "{rendered:?}");
        assert!(!rendered.contains('\u{9b}'), "{rendered:?}");
        assert!(rendered.contains(r"\u{9b}2J"), "{rendered}");
    }

    #[test]
    fn holds_lines_distinguishes_ordinary_and_restart_holds() {
        let doc = json!({
            "dispatch_hold": {
                "next": 6,
                "holds": [
                    {
                        "id": 1,
                        "host": "host-a",
                        "reason": "maintenance",
                        "by": "op",
                        "at": "20261218T160000Z"
                    },
                    {
                        "id": 2,
                        "host": "host-a",
                        "reason": "kernel update",
                        "by": "deploy",
                        "at": "20261218T160500Z",
                        "restart": true
                    },
                    {
                        "id": 3,
                        "reason": "fleet pause",
                        "by": "op",
                        "at": "20261218T161000Z"
                    },
                    {
                        "id": 4,
                        "host": "host-a",
                        "seats": ["impl-1"],
                        "reason": "disk",
                        "by": "op",
                        "at": "20261218T161500Z"
                    },
                    {
                        "id": 5,
                        "covers": {"kind": "role", "role": "impl"},
                        "reason": "typed",
                        "by": "op",
                        "at": "20261218T162000Z"
                    }
                ]
            }
        });
        let rendered = holds_lines(&doc, MAX_PREVIEW_BYTES).unwrap();
        let lines: Vec<_> = rendered.lines().collect();
        assert_eq!(
            lines,
            [
                "#1 every seat on host-a (except controller and deputy): maintenance (by op at 20261218T160000Z)",
                "#2 every seat on host-a (restart, including controller and deputy): kernel update (by deploy at 20261218T160500Z)",
                "#3 every seat (except controller and deputy): fleet pause (by op at 20261218T161000Z)",
                "#4 seats impl-1 on host-a: disk (by op at 20261218T161500Z)",
                "#5 {\"kind\":\"role\",\"role\":\"impl\"}: typed (by op at 20261218T162000Z)",
            ]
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
            diff.render(MAX_PREVIEW_BYTES),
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
        let rendered = schedules_lines(&schedules, MAX_PREVIEW_BYTES);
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
