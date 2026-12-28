//! Bounded excerpts for failed build and test notes.

use crate::hub::nats::MAX_MESSAGE_BYTES;
use crate::redact::{credentials, cut, redact};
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
    let room = body_limit.saturating_sub(encoded.len());
    if room < 6 {
        return;
    }

    let mut logs: Vec<_> = body["steps"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|step| step["status"] == "fail")
        .filter_map(|step| step["name"].as_str())
        .filter_map(|step| {
            let tail = redacted_tail(step).filter(|tail| !tail.is_empty())?;
            Some((step, tail, String::new()))
        })
        .collect();
    // Reserve the field and every possible row before budgeting escaped text.
    let empty_rows: Vec<_> = logs
        .iter()
        .map(|(step, _, _)| json!({"step": step, "text": ""}))
        .collect();
    let Ok(rows) = serde_json::to_vec(&empty_rows) else {
        return;
    };
    let overhead = r#","failure_logs":"#.len() + rows.len();
    // A single text byte can take six bytes in JSON.
    let mut left = limit.min(room.saturating_sub(overhead) / 6);
    if left == 0 {
        return;
    }

    let diagnostics = [&body["errors"], &body["tests"]["failures"]]
        .into_iter()
        .flat_map(|rows| rows.as_array().into_iter().flatten());

    // Spend the shared budget on reader-identified diagnostics before any tail.
    for row in diagnostics {
        let (Some(step), Some(message)) = (row["step"].as_str(), row["message"].as_str()) else {
            continue;
        };
        if let Some((_, _, text)) = logs.iter_mut().find(|(name, _, _)| *name == step)
            && left > 1
            && !message.is_empty()
        {
            let message = cut(diagnostic(message, checkout), left - 1);
            if !message.is_empty() {
                left -= message.len() + 1;
                text.push_str(&message);
                text.push('\n');
            }
        }
    }

    let count = logs.len();
    let excerpts: Vec<_> = logs
        .into_iter()
        .enumerate()
        .filter_map(|(index, (step, tail, mut text))| {
            let tail = String::from_utf8_lossy(&tail);
            let mut start = tail.len().saturating_sub(left / (count - index));
            while !tail.is_char_boundary(start) {
                start += 1;
            }
            text.push_str(&tail[start..]);
            left -= tail.len() - start;
            (!text.is_empty()).then(|| json!({"step": step, "text": text}))
        })
        .collect();
    if !excerpts.is_empty() {
        // Include step names, JSON structure and the new body field in the check.
        body["failure_logs"] = excerpts.into();
        if !serde_json::to_vec(body).is_ok_and(|bytes| bytes.len() <= body_limit) {
            body.as_object_mut().unwrap().remove("failure_logs");
        }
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
    if !line.contains(checkout) {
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
        return Some(if result.contains(checkout) {
            masked()
        } else {
            result
        });
    }

    let mut result = String::new();
    let mut written = 0;
    for (start, _) in line.match_indices(checkout) {
        if start < written
            || line[..start]
                .chars()
                .next_back()
                .is_some_and(|c| !c.is_whitespace() && !matches!(c, '\'' | '"' | '(' | '['))
        {
            continue;
        }
        let rest = &line[start + checkout.len()..];
        let end = rest
            .find(|c: char| c.is_whitespace() || matches!(c, ':' | '\'' | '"' | ')' | ']'))
            .unwrap_or(rest.len());
        let end = start + checkout.len() + end;
        if let Some(path) = relative_file(&line[start..end], checkout) {
            result.push_str(&line[written..start]);
            result.push_str(path);
            written = end;
        }
    }
    result.push_str(&line[written..]);
    Some(if result.contains(checkout) {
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
