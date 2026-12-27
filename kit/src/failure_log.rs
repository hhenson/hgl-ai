//! Bounded, note-only excerpts from the producer's existing step logs.
use crate::redact::credentials;
use serde_json::{Value, json};

/// Total UTF-8 bytes of excerpts carried by one result note.
fn limit() -> usize {
    std::env::var("HGL_AI_FAILURE_LOG_BYTES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(24 << 10)
}

pub fn attach(body: &mut Value, read: impl FnMut(&str) -> Option<Vec<u8>>) {
    let wire_room = crate::hub::nats::MAX_MESSAGE_BYTES
        .saturating_sub(serde_json::to_vec(body).map_or(usize::MAX, |bytes| bytes.len()))
        .saturating_sub(4096);
    attach_bounded(body, limit().min(wire_room / 6), read);
    if body.get("failure_logs").is_some()
        && serde_json::to_vec(&body["failure_logs"]).is_ok_and(|logs| logs.len() > wire_room)
    {
        body.as_object_mut().unwrap().remove("failure_logs");
    }
}

fn attach_bounded(body: &mut Value, limit: usize, mut read: impl FnMut(&str) -> Option<Vec<u8>>) {
    if body["status"] != "fail" || limit == 0 {
        return;
    }
    let failed: Vec<_> = body["steps"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|step| step["status"] == "fail")
        .filter_map(|step| step["name"].as_str())
        .collect();
    let mut left = limit;
    let mut logs = Vec::new();
    for (index, step) in failed.iter().enumerate() {
        let share = left / (failed.len() - index);
        if share == 0 {
            continue;
        }
        let Some(bytes) = read(step) else {
            continue;
        };
        let tail = String::from_utf8_lossy(&bytes);
        let mut text = String::new();
        // The existing readers have already identified these diagnostics.
        for row in [&body["errors"], &body["tests"]["failures"]]
            .into_iter()
            .flat_map(|rows| rows.as_array().into_iter().flatten())
            .filter(|row| row["step"].as_str() == Some(*step))
        {
            if let Some(message) = row["message"].as_str() {
                let message = crate::redact::redact(message);
                if text.len() + message.len() + 1 > share / 2 {
                    break;
                }
                text.push_str(&message);
                text.push('\n');
            }
        }
        let mut start = tail.len().saturating_sub(share - text.len());
        while !tail.is_char_boundary(start) {
            start += 1;
        }
        text.push_str(&tail[start..]);
        if !text.is_empty() {
            left -= text.len();
            logs.push(json!({"step": step, "text": text}));
        }
    }
    if !logs.is_empty() {
        body["failure_logs"] = logs.into();
    }
}

/// Remove the known checkout prefix from complete diagnostic paths before
/// the log reader applies its usual masks.
pub fn repository_line(line: &str, checkout: &str) -> Option<String> {
    let checkout = checkout.trim_end_matches('/');
    if !std::path::Path::new(checkout).is_absolute()
        || !line.contains(checkout)
        || credentials(line) != line
    {
        return None;
    }
    // A rustfmt header delimits the file with the line number, including when
    // one of the file's components contains a space.
    if let Some((path, location)) = line
        .strip_prefix("Diff in ")
        .and_then(|line| line.trim_end().strip_suffix(':'))
        .and_then(|line| line.rsplit_once(':'))
        && let Some(path) = relative_file(path, checkout)
        && !location.is_empty()
        && location.bytes().all(|byte| byte.is_ascii_digit())
    {
        let newline = if line.ends_with('\n') { "\n" } else { "" };
        return Some(format!("Diff in {path}:{location}:{newline}"));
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
        if let Some(path) = relative_file(&line[start..start + checkout.len() + end], checkout) {
            result.push_str(&line[written..start]);
            result.push_str(path);
            written = start + checkout.len() + end;
        }
    }
    if written == 0 {
        return None;
    }
    result.push_str(&line[written..]);
    Some(result)
}

fn relative_file<'a>(path: &'a str, checkout: &str) -> Option<&'a str> {
    use std::path::{Component, Path};
    let path = Path::new(path).strip_prefix(checkout).ok()?;
    (!path.as_os_str().is_empty()
        && path
            .components()
            .all(|part| matches!(part, Component::Normal(_))))
    .then(|| path.to_str())
    .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_steps_share_the_budget_after_prioritizing_reader_diagnostics() {
        let mut body = json!({
            "status":"fail",
            "steps":[{"name":"one","status":"fail"},{"name":"two","status":"fail"}],
            "errors":[{"step":"one","message":"failure"}]
        });
        let mut calls = Vec::new();
        attach_bounded(&mut body, 40, |step| {
            calls.push(step.to_owned());
            Some("é".repeat(20).into_bytes())
        });
        assert_eq!(calls, ["one", "two"]);
        let logs = body["failure_logs"].as_array().unwrap();
        assert!(logs[0]["text"].as_str().unwrap().starts_with("failure\n"));
        assert_eq!(
            logs.iter()
                .map(|log| log["text"].as_str().unwrap().len())
                .sum::<usize>(),
            40
        );
    }
}
