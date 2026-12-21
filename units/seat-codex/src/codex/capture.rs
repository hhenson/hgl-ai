//! The `codex` arm of v2's `Capture` (`crates/seats/src/adapter/capture.rs`).

use serde_json::Value;

use hgl_ai_kit::adaptor::capture::Capture;
use hgl_ai_kit::adaptor::turn::str_at;

/// Read one line of Codex's stream into `c`.
pub fn line(c: &mut Capture, line: &str) {
    c.line(line, codex);
}

fn codex(c: &mut Capture, v: &Value) {
    if str_at(v, "type") != Some("item.completed") {
        return;
    }
    let item = v.get("item").unwrap_or(&Value::Null);
    match str_at(item, "type") {
        Some("command_execution") => {
            let command = str_at(item, "command").map(String::from).or_else(|| {
                item.get("command").and_then(Value::as_array).map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(" ")
                })
            });
            let exit = item
                .get("exit_code")
                .and_then(Value::as_i64)
                .and_then(|n| i32::try_from(n).ok());
            if let Some(command) = command {
                c.command(&command, exit);
            }
        }
        Some("file_change") => {
            let n = item
                .get("changes")
                .and_then(Value::as_array)
                .map_or(1, |a| a.len() as u64);
            c.files(n);
        }
        // The CLI's reasoning summary: `text` in older versions, `summary` parts in
        // newer ones. Both are runtime-generated summaries, never the raw chain.
        Some("reasoning") => {
            let mut text = str_at(item, "text").unwrap_or("").to_string();
            if let Some(parts) = item.get("summary").and_then(Value::as_array) {
                for part in parts {
                    let part = part.as_str().or_else(|| str_at(part, "text"));
                    if let Some(part) = part.filter(|p| !p.trim().is_empty()) {
                        if !text.is_empty() {
                            text.push('\n');
                        }
                        text.push_str(part);
                    }
                }
            }
            c.thinking("summary", &text);
        }
        Some("agent_message") => {
            if let Some(text) = str_at(item, "text") {
                c.summary(text);
            }
        }
        _ => {}
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::adaptor::capture::{Captured, THINKING_MAX, TurnAction};

    fn capture(lines: &[&str]) -> Captured {
        let mut c = Capture::new(true);
        for l in lines {
            line(&mut c, l);
        }
        c.finish()
    }

    #[test]
    fn codex_commands_carry_their_exit_and_agent_message_is_the_summary() {
        let c = capture(&[
            r#"{"type":"item.completed","item":{"type":"command_execution","command":"cargo fmt --all --check","exit_code":0}}"#,
            r#"{"type":"item.completed","item":{"type":"command_execution","command":["git","status"],"exit_code":1}}"#,
            r#"{"type":"item.completed","item":{"type":"file_change","changes":[{"path":"a"},{"path":"b"}]}}"#,
            r#"{"type":"item.completed","item":{"type":"agent_message","text":"Done; two findings."}}"#,
        ]);
        assert_eq!(c.summary.as_deref(), Some("Done; two findings."));
        assert_eq!(c.files_changed, 2);
        assert_eq!(c.actions.len(), 2);
        assert!(
            matches!(&c.actions[1], TurnAction::Command { argv, exit, .. } if argv == "git status" && *exit == Some(1))
        );
    }
    #[test]
    fn codex_reasoning_text_and_summary_parts_are_captured() {
        let c = capture(&[
            r#"{"type":"item.completed","item":{"type":"reasoning","text":"one"}}"#,
            r#"{"type":"item.completed","item":{"type":"reasoning","summary":[{"type":"summary_text","text":"two"},{"type":"summary_text","text":"three"}]}}"#,
            r#"{"type":"item.completed","item":{"type":"agent_message","text":"Done"}}"#,
        ]);
        let t = c.thinking.expect("thinking");
        assert_eq!(t.kind, "summary");
        assert_eq!(t.text, "one\n\ntwo\nthree");
        assert_eq!(c.summary.as_deref(), Some("Done"));
    }
    #[test]
    fn a_url_credential_cut_at_the_thinking_boundary_is_dropped() {
        let pad = "a".repeat(THINKING_MAX - 21);
        let raw = format!("{pad} https://user:hunter2@example.com");
        let mut c = Capture::new(true);
        c.thinking("summary", &raw);
        let t = c.finish().thinking.expect("thinking");
        assert!(t.truncated);
        let stored = t.text;
        assert!(!stored.contains("hunter2"), "password survived: {stored}");
        assert!(!stored.contains("https://user:"), "url survived: {stored}");
        assert!(stored.len() <= THINKING_MAX);
    }
    #[test]
    fn disabled_or_unreadable_lines_capture_nothing() {
        let mut c = Capture::new(false);
        line(
            &mut c,
            r#"{"type":"item.completed","item":{"type":"agent_message","text":"ignored"}}"#,
        );
        assert_eq!(c.finish(), Captured::default());
        assert_eq!(capture(&["not json", "{}"]), Captured::default());
    }
}
