//! Bounded excerpts for failed build and test notes.

use crate::hub::nats::MAX_MESSAGE_BYTES;
use crate::redact::{credentials, redact, replace_path_matches};
use regex::Regex;
use serde_json::{Value, json};
use std::path::{Component, Path};
use std::sync::LazyLock;

const DEFAULT_TEXT_BYTES: usize = 24 << 10;
// Leave space for the note envelope, which is stamped after the body is prepared.
const ENVELOPE_BYTES: usize = 4096;

/// Attach excerpts using the producer's existing step log reader. The callback
/// supplies a tail already masked in its original log context, with known
/// checkout paths made relative before path masking (see [`CheckoutPaths::repository_line`]).
/// Pass the same checkout, when known, to normalize the summary diagnostics.
pub fn attach(
    body: &mut Value,
    checkout: Option<&str>,
    redacted_tail: impl FnMut(&str) -> Option<Vec<u8>>,
) {
    attach_with_priority(body, checkout, tail_reader(redacted_tail));
}

/// Already redacted excerpt material for one failed step.
pub struct StepExcerpt {
    pub priority: Vec<String>,
    pub tail: Vec<u8>,
}

/// Read priority blocks and a tail on demand. Priority blocks precede summary
/// diagnostics and the ordinary tail in the same text and wire budget.
pub fn attach_with_priority(
    body: &mut Value,
    checkout: Option<&str>,
    read: impl FnMut(&str) -> Option<StepExcerpt>,
) {
    let limit = std::env::var("HGL_AI_FAILURE_LOG_BYTES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(DEFAULT_TEXT_BYTES);
    attach_priority_bounded(body, checkout, limit, read);
}

#[cfg(test)]
fn attach_bounded(
    body: &mut Value,
    checkout: Option<&str>,
    limit: usize,
    redacted_tail: impl FnMut(&str) -> Option<Vec<u8>>,
) {
    attach_priority_bounded(body, checkout, limit, tail_reader(redacted_tail));
}

fn tail_reader(
    mut read: impl FnMut(&str) -> Option<Vec<u8>>,
) -> impl FnMut(&str) -> Option<StepExcerpt> {
    move |step| {
        let tail = read(step).filter(|tail| !tail.is_empty())?;
        Some(StepExcerpt {
            priority: Vec::new(),
            tail,
        })
    }
}

fn attach_priority_bounded(
    body: &mut Value,
    checkout: Option<&str>,
    limit: usize,
    mut read: impl FnMut(&str) -> Option<StepExcerpt>,
) {
    if body["status"] != "fail" || limit == 0 {
        return;
    }
    let body_limit = MAX_MESSAGE_BYTES - ENVELOPE_BYTES;
    let Ok(encoded) = serde_json::to_vec(body) else {
        return;
    };
    let mut room = body_limit
        .saturating_sub(encoded.len())
        .saturating_sub(r#","failure_logs":[]"#.len());
    if room == 0 {
        return;
    }
    let mut left = limit;
    let checkout = checkout.and_then(CheckoutPaths::new);

    let diagnostics = [&body["errors"], &body["tests"]["failures"]];
    let logs: Vec<_> = body["steps"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|step| step["status"] == "fail")
        .filter_map(|step| step["name"].as_str())
        .filter_map(|step| {
            let row = json!({"step": step, "text": ""});
            let overhead = serde_json::to_vec(&row).expect("row is JSON").len();
            if room <= overhead {
                return None;
            }
            let StepExcerpt { priority, tail } = read(step)?;
            let tail = String::from_utf8(tail)
                .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
            let mut priority = priority;
            for block in &mut priority {
                if block.ends_with('\n') {
                    block.pop();
                }
            }
            priority.retain(|block| !block.is_empty());
            let messages: Vec<_> = diagnostics
                .into_iter()
                .flat_map(|rows| rows.as_array().into_iter().flatten())
                .filter(|row| row["step"].as_str() == Some(step))
                .filter_map(|row| row["message"].as_str())
                .filter(|message| !message.is_empty())
                .map(|message| diagnostic(message, checkout.as_ref()))
                .collect();
            let minimum = messages
                .iter()
                .filter_map(|message| message.chars().next())
                .map(|c| wire_bytes(c) + 2) // diagnostic newline
                .chain(
                    priority
                        .iter()
                        .filter_map(|block| block.chars().next())
                        .map(wire_bytes),
                )
                .chain(tail.chars().next_back().map(wire_bytes))
                .min()?;
            Some((step, tail, overhead, minimum, priority, messages))
        })
        .collect();
    let count = logs.len();
    let mut excerpts = Vec::new();
    for (index, (step, tail, overhead, minimum, priority, messages)) in logs.iter().enumerate() {
        let remaining = count - index;
        let overhead = overhead + usize::from(!excerpts.is_empty());
        let minimum = overhead + minimum;
        if left == 0 || room < minimum {
            continue;
        }
        let share = left / remaining;

        // Reserve the cheapest eligible text for later rows that fit.
        let mut reserved = 0;
        for (_, _, later_overhead, later_minimum, _, _) in &logs[index + 1..] {
            let cost = later_overhead + later_minimum + 1; // comma between rows
            if cost <= room - minimum - reserved {
                reserved += cost;
            }
        }
        let wire_share = minimum + (room - minimum - reserved) / remaining;
        let mut budget = TextBudget {
            bytes: share,
            wire: wire_share - overhead,
        };
        let mut text = String::new();
        for block in priority {
            let end: usize = block
                .chars()
                .take_while(|&c| budget.take(c))
                .map(char::len_utf8)
                .sum();
            if end == 0 {
                continue;
            }
            text.push_str(&block[..end]);
            if !budget.take('\n') {
                // The prefix can end the excerpt without a separator.
                budget.bytes = 0;
                break;
            }
            text.push('\n');
        }
        for message in messages {
            if budget.bytes < 2 || budget.wire < 3 {
                break;
            }
            budget.bytes -= 1;
            budget.wire -= 2;
            let end = message
                .chars()
                .take_while(|&c| budget.take(c))
                .map(char::len_utf8)
                .sum();
            if end == 0 {
                budget.bytes += 1;
                budget.wire += 2;
                continue;
            }
            text.push_str(&message[..end]);
            text.push('\n');
        }

        let tail_bytes: usize = tail
            .chars()
            .rev()
            .take_while(|&c| budget.take(c))
            .map(char::len_utf8)
            .sum();
        text.push_str(&tail[tail.len() - tail_bytes..]);
        if !text.is_empty() {
            left -= text.len();
            room -= wire_share - budget.wire;
            excerpts.push(json!({"step": step, "text": text}));
        }
    }
    if !excerpts.is_empty() {
        // Include step names, JSON structure and the new body field in the check.
        body["failure_logs"] = excerpts.into();
        if !serde_json::to_vec(body).is_ok_and(|bytes| bytes.len() <= body_limit) {
            body.as_object_mut().unwrap().remove("failure_logs");
        }
    }
}

struct TextBudget {
    bytes: usize,
    wire: usize,
}

impl TextBudget {
    fn take(&mut self, c: char) -> bool {
        let bytes = c.len_utf8();
        let wire = wire_bytes(c);
        if self.bytes < bytes || self.wire < wire {
            return false;
        }
        self.bytes -= bytes;
        self.wire -= wire;
        true
    }
}

fn wire_bytes(c: char) -> usize {
    match c {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
        '\u{0}'..='\u{1f}' => 6,
        _ => c.len_utf8(),
    }
}

fn diagnostic(message: &str, checkout: Option<&CheckoutPaths<'_>>) -> String {
    let Some(checkout) = checkout else {
        return redact(message);
    };
    // Mask credentials across the whole diagnostic before treating paths line by line.
    let message = credentials(message);
    let mut normalized = String::new();
    for line in message.split_inclusive('\n') {
        let relative = checkout.repository_line(line);
        normalized.push_str(relative.as_deref().unwrap_or(line));
    }
    redact(&normalized)
}

/// A checkout matcher that can be reused across a producer's log lines.
pub struct CheckoutPaths<'a> {
    checkout: &'a str,
    prefix: Regex,
}

static ABSOLUTE_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    let root = if cfg!(windows) {
        r"(?:[A-Za-z]:[\\/]|[\\/]{2})"
    } else {
        "/"
    };
    Regex::new(&format!(r#"{root}[^\s"'\x60<>(),:;=\[\]{{}}|&\x1b]*"#))
        .expect("absolute path token")
});

static QUOTED_TEXT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""([^"\r\n]*)"|'([^'\r\n]*)'"#).expect("quoted path pattern"));

// An explicit file field can carry punctuation that otherwise separates tokens.
static FILE_FIELD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"\bfile=([^\s"'\x60\x1b]+)"#).expect("file path field"));

/// Parse a rustfmt diff header into its path and line number.
pub fn formatter_path(line: &str) -> Option<(&str, &str)> {
    let (path, location) = line
        .strip_prefix("Diff in ")?
        .trim_end()
        .strip_suffix(':')?
        .rsplit_once(':')?;
    (!location.is_empty() && location.bytes().all(|byte| byte.is_ascii_digit()))
        .then_some((path, location))
}

fn absolute_parent_path(path: &str) -> bool {
    let path = Path::new(path);
    path.is_absolute() && path.components().any(|part| part == Component::ParentDir)
}

fn has_absolute_parent_path(line: &str) -> bool {
    formatter_path(line).is_some_and(|(path, _)| absolute_parent_path(path))
        || FILE_FIELD
            .captures_iter(line)
            .any(|field| absolute_parent_path(&field[1]))
        || QUOTED_TEXT.captures_iter(line).any(|quoted| {
            quoted
                .get(1)
                .or_else(|| quoted.get(2))
                .is_some_and(|path| absolute_parent_path(path.as_str()))
        })
        || replace_path_matches(
            line,
            ABSOLUTE_TOKEN.find_iter(line).map(|m| m.range()),
            |span| absolute_parent_path(&line[span.clone()]).then_some((span.end, "")),
        )
        .is_some()
}

impl<'a> CheckoutPaths<'a> {
    pub fn new(checkout: &'a str) -> Option<Self> {
        let checkout = checkout.trim_end_matches(std::path::is_separator);
        if !Path::new(checkout).is_absolute() {
            return None;
        }
        let separator = if cfg!(windows) { r"[\\/]" } else { "/" };
        let between = format!(r"{separator}+(?:\.{separator}+)*");
        let mut pattern = String::new();
        if checkout.starts_with(std::path::is_separator) {
            pattern.push_str(&between);
        }
        let parts = checkout
            .split(std::path::is_separator)
            .filter(|part| !part.is_empty() && *part != ".")
            .map(regex::escape)
            .collect::<Vec<_>>();
        pattern.push_str(&parts.join(&between));
        let prefix = Regex::new(&pattern).ok()?;
        Some(Self { checkout, prefix })
    }

    /// Make complete checkout paths relative before applying the reader's
    /// usual masks. Use only after checking original multiline and decoded
    /// credential masks. Ambiguous paths are masked without filesystem lookup.
    pub fn repository_line(&self, line: &str) -> Option<String> {
        let ambiguous = has_absolute_parent_path(line);
        let prefix = &self.prefix;
        let checkout = self.checkout;
        if !ambiguous && !prefix.is_match(line) {
            return None;
        }

        let newline = if line.ends_with("\r\n") {
            "\r\n"
        } else if line.ends_with('\n') {
            "\n"
        } else {
            ""
        };
        let masked = || format!("[redacted]{newline}");
        if ambiguous || credentials(line) != line {
            return Some(masked());
        }

        // A rustfmt header delimits the file even when the path contains spaces.
        if let Some((path, location)) = formatter_path(line)
            && let Some(path) = relative_file(path, checkout)
        {
            let result = format!("Diff in {path}:{location}:{newline}");
            return Some(if prefix.is_match(&result) {
                masked()
            } else {
                result
            });
        }

        let result =
            replace_path_matches(line, prefix.find_iter(line).map(|m| m.range()), |span| {
                let rest = &line[span.end..];
                let end = rest
                    .find(|c: char| c.is_whitespace() || matches!(c, ':' | '\'' | '"' | ')' | ']'))
                    .map_or(line.len(), |end| span.end + end);
                let path = relative_file(&line[span.start..end], checkout)?;
                Some((end, path))
            })
            .unwrap_or_else(masked);
        Some(if prefix.is_match(&result) {
            masked()
        } else {
            result
        })
    }
}

fn relative_file<'a>(path: &'a str, checkout: &str) -> Option<&'a str> {
    let path = Path::new(path).strip_prefix(checkout).ok()?;
    if path.as_os_str().is_empty()
        || !path
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
    {
        return None;
    }
    path.to_str()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repository_line(line: &str, checkout: &str) -> Option<String> {
        CheckoutPaths::new(checkout)?.repository_line(line)
    }

    fn checkout() -> String {
        if cfg!(windows) {
            [r"C:\", "Users", r"\fixture\checkout"].concat()
        } else {
            ["/", "home", "/fixture/checkout"].concat()
        }
    }

    fn failed_note() -> Value {
        json!({
            "status": "fail",
            "steps": [
                {"name": "format", "status": "fail"},
                {"name": "unit", "status": "fail"},
                {"name": "missing", "status": "fail"},
                {"name": "empty", "status": "fail"},
                {"name": "ok", "status": "pass"},
            ],
            "errors": [{"step": "format", "message": "formatter failed token=example-secret"}],
            "tests": {"failures": [{"step": "unit", "message": "assertion failed"}]},
        })
    }

    #[test]
    fn both_failed_steps_share_one_budget_after_redaction() {
        let checkout = checkout();
        let path = Path::new(&checkout).join("src/some file.rs");
        let header = format!("Diff in {}:17:\n", path.display());
        let relative = repository_line(&header, &checkout).unwrap();
        let mut body = failed_note();
        body["errors"][0]["message"] =
            format!("{header}formatter failed token=example-secret").into();
        let tail = format!(
            "{}\n{}",
            "é".repeat(DEFAULT_TEXT_BYTES),
            redact("token=producer-secret")
        );
        let mut calls = Vec::new();
        attach_bounded(&mut body, Some(&checkout), DEFAULT_TEXT_BYTES, |step| {
            calls.push(step.to_owned());
            match step {
                "format" => Some(format!("{relative}{}", "-old\n+new\n").into_bytes()),
                "unit" => Some(tail.as_bytes().to_vec()),
                "empty" => Some(Vec::new()),
                _ => None,
            }
        });

        assert_eq!(calls, ["format", "unit", "missing", "empty"]);
        let logs = body["failure_logs"].as_array().unwrap();
        assert_eq!(logs.len(), 2);
        assert_eq!(logs[0]["step"], "format");
        assert_eq!(logs[1]["step"], "unit");
        let format = logs[0]["text"].as_str().unwrap();
        let unit = logs[1]["text"].as_str().unwrap();
        assert!(format.starts_with("Diff in src/some file.rs:17:\nformatter failed [redacted]\n"));
        assert!(format.ends_with("Diff in src/some file.rs:17:\n-old\n+new\n"));
        assert!(unit.starts_with("assertion failed\n"));
        assert!(unit.ends_with("[redacted]"));
        assert!(format.len() + unit.len() <= DEFAULT_TEXT_BYTES);
        assert!(format.len() + unit.len() >= DEFAULT_TEXT_BYTES - 1);
    }

    #[test]
    fn json_escaping_fits_in_the_encoded_note() {
        let mut note = json!({"env": {"kind": "note.test"}, "body": failed_note()});
        note["body"]["errors"][0]["message"] = "\0".repeat(DEFAULT_TEXT_BYTES).into();
        let size = serde_json::to_vec(&note["body"]).unwrap().len();
        note["body"]["padding"] = "a"
            .repeat(MAX_MESSAGE_BYTES - ENVELOPE_BYTES - size - 8192)
            .into();
        attach_bounded(&mut note["body"], None, DEFAULT_TEXT_BYTES, |_| {
            Some(vec![0])
        });
        let excerpts = note["body"]["failure_logs"].as_array().unwrap();
        let text = excerpts[0]["text"].as_str().unwrap();
        assert!(text.starts_with("\0"));
        assert!(text.len() < DEFAULT_TEXT_BYTES);
        assert!(
            serde_json::to_vec(&note["body"]).unwrap().len() <= MAX_MESSAGE_BYTES - ENVELOPE_BYTES
        );
        assert!(serde_json::to_vec(&note).unwrap().len() <= MAX_MESSAGE_BYTES);
    }

    #[test]
    fn a_long_first_diagnostic_leaves_room_for_the_second_step() {
        let mut body = failed_note();
        body["errors"][0]["message"] = "x".repeat(DEFAULT_TEXT_BYTES).into();
        attach_bounded(&mut body, None, DEFAULT_TEXT_BYTES, |step| {
            matches!(step, "format" | "unit").then(|| b"tail".to_vec())
        });
        let logs = body["failure_logs"].as_array().unwrap();
        assert_eq!(logs.len(), 2);
        assert_eq!(
            logs[0]["text"].as_str().unwrap().len(),
            DEFAULT_TEXT_BYTES / 2
        );
        assert_eq!(logs[1]["text"], "assertion failed\ntail");
    }

    #[test]
    fn a_single_row_can_fit_when_all_rows_cannot() {
        let mut body = failed_note();
        let size = serde_json::to_vec(&body).unwrap().len();
        body["padding"] = "x"
            .repeat(MAX_MESSAGE_BYTES - ENVELOPE_BYTES - size - 70)
            .into();
        attach_bounded(&mut body, None, DEFAULT_TEXT_BYTES, |_| {
            Some(b"tail".to_vec())
        });
        let logs = body["failure_logs"].as_array().unwrap();
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0]["step"], "format");
    }

    #[test]
    fn a_long_step_name_leaves_wire_room_for_the_next_row() {
        let step = "a".repeat(40);
        let mut body = failed_note();
        body["steps"][0]["name"] = json!(&step);
        body["errors"][0]["step"] = json!(&step);
        body["errors"][0]["message"] = "x".repeat(1024).into();
        body["padding"] = "".into();
        let size = serde_json::to_vec(&body).unwrap().len();
        let field = r#","failure_logs":[]"#.len();
        body["padding"] = "x"
            .repeat(MAX_MESSAGE_BYTES - ENVELOPE_BYTES - size - field - 100)
            .into();
        attach_bounded(&mut body, None, DEFAULT_TEXT_BYTES, |name| {
            (name == step || name == "unit").then(|| b"tail".to_vec())
        });
        let logs = body["failure_logs"].as_array().unwrap();
        assert_eq!(logs.len(), 2);
        assert_eq!(logs[0]["step"], step);
        assert!(logs[0]["text"].as_str().unwrap().starts_with('x'));
        assert_eq!(logs[1]["step"], "unit");
    }

    #[cfg(unix)]
    #[test]
    fn checkout_components_can_have_redundant_separators_and_dots() {
        let checkout = "/srv/work/tree";
        for path in ["/srv/work/./tree", "/srv//work/tree", checkout] {
            let line = format!("file={path}/src/lib.rs:17");
            assert_eq!(
                repository_line(&line, checkout).as_deref(),
                Some("file=src/lib.rs:17"),
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn parent_components_are_masked_even_before_the_checkout_name() {
        let checkout = CheckoutPaths::new("/srv/work/tree").unwrap();
        for line in [
            "file=/srv/work/other/../tree/src/lib.rs:17\n",
            "file=/srv/work/other,dir/../tree/src/lib.rs:17\n",
            "-I/srv/work/other/../tree/src/lib.rs\n",
            "\x1b[31m/srv/work/other/../tree/src/lib.rs\x1b[0m\n",
            "open \"/srv/work/other dir/../tree/src/lib.rs\"\n",
            "Diff in /srv/work/other dir/../tree/src/lib.rs:17:\n",
        ] {
            assert_eq!(
                checkout.repository_line(line).as_deref(),
                Some("[redacted]\n")
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn relative_parent_paths_are_preserved() {
        let checkout = CheckoutPaths::new("/srv/work/tree").unwrap();
        for line in [
            r#"+ const TEXT: &str = include_str!("fixtures/../shared.txt");"#,
            "compare /tmp/output with fixtures/../shared.txt",
            "file=/srv/work/other,dir compare fixtures/../shared.txt",
        ] {
            assert_eq!(checkout.repository_line(line), None);
        }
    }

    #[test]
    fn short_diagnostic_fits_without_the_more_expensive_tail() {
        let mut body = failed_note();
        body["errors"][0]["message"] = "x".into();
        body["padding"] = "".into();
        let base = serde_json::to_vec(&body).unwrap().len();
        let row = serde_json::to_vec(&json!([{"step": "format", "text": "x\n"}])).unwrap();
        let field = r#","failure_logs":"#.len();
        body["padding"] = "x"
            .repeat(MAX_MESSAGE_BYTES - ENVELOPE_BYTES - base - field - row.len())
            .into();
        attach_bounded(&mut body, None, DEFAULT_TEXT_BYTES, |step| {
            (step == "format").then(|| vec![0])
        });
        assert_eq!(body["failure_logs"][0]["text"], "x\n");
    }

    #[test]
    fn paths_do_not_expose_checkout_or_credentials() {
        let checkout = checkout();
        let path = Path::new(&checkout).join("src/lib.rs");
        let path = path.display();
        assert_eq!(
            repository_line(&format!(" --> {path}:17:3\n"), &checkout).as_deref(),
            Some(" --> src/lib.rs:17:3\n"),
        );
        assert_eq!(
            repository_line(&format!("token=\"{path}\"\n"), &checkout).as_deref(),
            Some("[redacted]\n"),
        );
        assert_eq!(
            repository_line(&format!(" --> {checkout}-other/src/lib.rs:17\n"), &checkout)
                .as_deref(),
            Some("[redacted]\n"),
        );
        assert_eq!(
            repository_line(&format!("Diff in {checkout}/../lib.rs:17:\n"), &checkout).as_deref(),
            Some("[redacted]\n"),
        );
    }

    #[test]
    fn producer_priority_uses_the_actual_body_budget() {
        let fixture = json!({
            "status": "fail",
            "steps": [{"name": "format", "status": "fail"}],
            "padding": "",
        });
        let body_limit = MAX_MESSAGE_BYTES - ENVELOPE_BYTES;
        let base = serde_json::to_vec(&fixture).unwrap().len();
        let mut body = fixture.clone();
        body["padding"] = "x".repeat(body_limit - base - 100).into();
        let calls = std::cell::Cell::new(0);
        let mut read = |_: &str| {
            calls.set(calls.get() + 1);
            Some(StepExcerpt {
                priority: vec![format!("Diff in src/lib.rs:17:\n{}", "\"".repeat(200))],
                tail: b"ordinary tail".to_vec(),
            })
        };
        attach_priority_bounded(&mut body, None, 80, &mut read);
        let excerpt = body["failure_logs"][0]["text"].as_str().unwrap();
        assert!(excerpt.starts_with("Diff in src/lib.rs:17:\n\""));
        assert!(excerpt.len() <= 80);
        assert!(serde_json::to_vec(&body).unwrap().len() <= body_limit);

        assert_eq!(calls.replace(0), 1);

        let mut full = fixture.clone();
        full["padding"] = "x".repeat(body_limit - base).into();
        attach_priority_bounded(&mut full, None, 80, &mut read);
        assert!(full.get("failure_logs").is_none());
        assert_eq!(calls.get(), 0);

        let mut disabled = fixture;
        attach_priority_bounded(&mut disabled, None, 0, read);
        assert!(disabled.get("failure_logs").is_none());
        assert_eq!(calls.get(), 0);
    }

    #[test]
    fn clips_priority_when_only_the_prefix_fits() {
        let mut fixture = json!({
            "status": "fail",
            "steps": [{"name": "format", "status": "fail"}],
            "padding": "",
        });
        let body_limit = MAX_MESSAGE_BYTES - ENVELOPE_BYTES;
        let base = serde_json::to_vec(&fixture).unwrap().len();
        let row = json!({"step": "format", "text": ""});
        let overhead = serde_json::to_vec(&row).unwrap().len();
        let field = r#","failure_logs":[]"#.len();
        fixture["padding"] = "x".repeat(body_limit - base - field - overhead - 2).into();

        for tail in [b"tail".as_slice(), b"".as_slice()] {
            let mut body = fixture.clone();
            attach_priority_bounded(&mut body, None, DEFAULT_TEXT_BYTES, |_| {
                Some(StepExcerpt {
                    priority: vec!["Diff in src/lib.rs:17:".into()],
                    tail: tail.to_vec(),
                })
            });
            assert_eq!(body["failure_logs"][0]["text"], "Di");
            assert_eq!(serde_json::to_vec(&body).unwrap().len(), body_limit);
        }
    }

    #[test]
    fn passing_notes_and_disabled_excerpts_skip_the_reader() {
        let mut pass = json!({"status": "pass"});
        let mut fail = failed_note();
        attach_bounded(&mut pass, None, DEFAULT_TEXT_BYTES, |_| {
            panic!("passing note")
        });
        attach_bounded(&mut fail, None, 0, |_| panic!("excerpts disabled"));
        assert!(pass.get("failure_logs").is_none());
        assert!(fail.get("failure_logs").is_none());
    }
}
