//! Bounded excerpts for failed build and test notes.

use crate::hub::nats::MAX_MESSAGE_BYTES;
use crate::redact::{credentials, redact, replace_path_matches};
use regex::Regex;
use serde_json::{Value, json};
use std::path::{Component, Path};

const DEFAULT_TEXT_BYTES: usize = 24 << 10;
// Leave space for the note envelope, which is stamped after the body is prepared.
const ENVELOPE_BYTES: usize = 4096;

/// Attach excerpts using the producer's existing step log reader. The callback
/// supplies a tail already masked in its original log context, with known
/// checkout paths made relative before path masking (see [`repository_line`]).
/// Pass the same checkout, when known, to normalize the summary diagnostics.
pub fn attach(
    body: &mut Value,
    checkout: Option<&str>,
    redacted_tail: impl FnMut(&str) -> Option<Vec<u8>>,
) {
    let limit = std::env::var("HGL_AI_FAILURE_LOG_BYTES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(DEFAULT_TEXT_BYTES);
    attach_bounded(body, checkout, limit, redacted_tail);
}

fn attach_bounded(
    body: &mut Value,
    checkout: Option<&str>,
    limit: usize,
    mut redacted_tail: impl FnMut(&str) -> Option<Vec<u8>>,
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

    let logs: Vec<_> = body["steps"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|step| step["status"] == "fail")
        .filter_map(|step| step["name"].as_str())
        .filter_map(|step| {
            let tail = redacted_tail(step).filter(|tail| !tail.is_empty())?;
            Some((step, tail))
        })
        .collect();
    let diagnostics = || {
        [&body["errors"], &body["tests"]["failures"]]
            .into_iter()
            .flat_map(|rows| rows.as_array().into_iter().flatten())
    };
    let count = logs.len();
    let mut excerpts = Vec::new();
    for (index, (step, tail)) in logs.into_iter().enumerate() {
        let remaining = count - index;
        let empty_row = json!({"step": step, "text": ""});
        let overhead = serde_json::to_vec(&empty_row).expect("row is JSON").len()
            + usize::from(!excerpts.is_empty());
        if left == 0 || room <= overhead {
            continue;
        }
        let share = left / remaining;
        let wire_share = room / remaining;
        // In a nearly full note, admit a row when it fits in the total room.
        let wire_share = if wire_share > overhead {
            wire_share
        } else {
            room
        };
        let mut budget = TextBudget {
            bytes: share,
            wire: wire_share - overhead,
        };
        let mut text = String::new();
        for message in diagnostics()
            .filter(|row| row["step"].as_str() == Some(step))
            .filter_map(|row| row["message"].as_str())
            .filter(|message| !message.is_empty())
        {
            if budget.bytes < 2 || budget.wire < 3 {
                break;
            }
            let message = diagnostic(message, checkout);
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

        let tail = String::from_utf8_lossy(&tail);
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
        let wire = match c {
            '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
            '\u{0}'..='\u{1f}' => 6,
            _ => bytes,
        };
        if self.bytes < bytes || self.wire < wire {
            return false;
        }
        self.bytes -= bytes;
        self.wire -= wire;
        true
    }
}

fn diagnostic(message: &str, checkout: Option<&str>) -> String {
    let Some(checkout) = checkout.and_then(checkout_prefix) else {
        return redact(message);
    };
    // Mask credentials across the whole diagnostic before treating paths line by line.
    let message = credentials(message);
    let mut normalized = String::new();
    for line in message.split_inclusive('\n') {
        let relative = repository_line(line, checkout);
        normalized.push_str(relative.as_deref().unwrap_or(line));
    }
    redact(&normalized)
}

/// Make complete checkout paths relative before the producer's usual masks.
/// Use on complete log lines only, after checking the original reader's
/// multiline and decoded credential masks. A line whose checkout cannot be
/// fully removed is returned masked, including when the checkout is outside a
/// home directory. `None` means the reader should use its ordinary masking.
pub fn repository_line(line: &str, checkout: &str) -> Option<String> {
    let checkout = checkout_prefix(checkout)?;
    let first = checkout
        .split(std::path::is_separator)
        .find(|part| !part.is_empty() && *part != ".")?;
    if !line.contains(first) {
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
    if !prefix.is_match(line) {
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
    if credentials(line) != line {
        return Some(masked());
    }

    // A rustfmt header delimits the file even when the path contains spaces.
    if let Some((path, location)) = line
        .strip_prefix("Diff in ")
        .and_then(|line| line.trim_end().strip_suffix(':'))
        .and_then(|line| line.rsplit_once(':'))
        && let Some(path) = relative_file(path, checkout)
        && !location.is_empty()
        && location.bytes().all(|byte| byte.is_ascii_digit())
    {
        let result = format!("Diff in {path}:{location}:{newline}");
        return Some(if prefix.is_match(&result) {
            masked()
        } else {
            result
        });
    }

    let result = replace_path_matches(line, prefix.find_iter(line).map(|m| m.range()), |span| {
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

fn checkout_prefix(checkout: &str) -> Option<&str> {
    let checkout = checkout.trim_end_matches(std::path::is_separator);
    Path::new(checkout).is_absolute().then_some(checkout)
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
