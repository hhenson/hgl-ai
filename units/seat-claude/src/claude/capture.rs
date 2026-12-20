//! The `claude` arm of v2's `Capture` (`crates/seats/src/adapter/capture.rs`).

use serde_json::Value;

use hgl_ai_kit::adaptor::capture::Capture;
use hgl_ai_kit::adaptor::turn::str_at;

/// Read one line of Claude Code's stream into `c`.
pub fn line(c: &mut Capture, line: &str) {
    c.line(line, claude);
}

fn claude(c: &mut Capture, v: &Value) {
    match str_at(v, "type") {
        Some("assistant") => {
            let Some(blocks) = v.pointer("/message/content").and_then(Value::as_array) else {
                return;
            };
            for block in blocks {
                match str_at(block, "type") {
                    Some("tool_use") => {
                        let name = str_at(block, "name").unwrap_or("");
                        let input = block.get("input").unwrap_or(&Value::Null);
                        if name.eq_ignore_ascii_case("bash") {
                            if let Some(command) = str_at(input, "command") {
                                c.command(command, None);
                            }
                        } else if matches!(name, "Edit" | "Write" | "MultiEdit" | "NotebookEdit") {
                            c.files(1);
                        }
                    }
                    // The runtime's thinking display. Anthropic documents that nonempty
                    // thinking blocks in summarized display mode hold the runtime's
                    // summary, so this is never labelled full text. `redacted_thinking`
                    // is encrypted and is skipped.
                    Some("thinking") => {
                        if let Some(text) = str_at(block, "thinking") {
                            c.thinking("summary", text);
                        }
                    }
                    _ => {}
                }
            }
        }
        Some("result") => {
            if let Some(text) = str_at(v, "result") {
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
    fn claude_tool_calls_become_commands_and_file_changes() {
        let c = capture(&[
            r#"{"type":"assistant","message":{"content":[
                {"type":"tool_use","name":"Bash","input":{"command":"cargo test -p hgl-ai-proto"}},
                {"type":"tool_use","name":"Edit","input":{"file_path":"src/lib.rs"}},
                {"type":"tool_use","name":"Write","input":{"file_path":"src/b.rs"}},
                {"type":"text","text":"working"}]}}"#,
            r#"{"type":"result","is_error":false,"result":"All tests passed."}"#,
        ]);
        assert_eq!(c.summary.as_deref(), Some("All tests passed."));
        assert_eq!(c.files_changed, 2);
        assert_eq!(
            c.actions,
            [TurnAction::Command {
                at: c.actions[0].at().to_string(),
                argv: "cargo test -p hgl-ai-proto".into(),
                exit: None,
            }]
        );
    }

    #[test]
    fn claude_thinking_is_captured_and_redacted_thinking_is_never() {
        let c = capture(&[
            r#"{"type":"assistant","message":{"content":[
                {"type":"thinking","thinking":"first thought"},
                {"type":"redacted_thinking","data":"encrypted"},
                {"type":"text","text":"OK"}]}}"#,
            r#"{"type":"assistant","message":{"content":[
                {"type":"thinking","thinking":"second thought"}]}}"#,
        ]);
        let t = c.thinking.expect("thinking");
        assert_eq!(t.kind, "summary");
        assert_eq!(t.text, "first thought\n\nsecond thought");
        assert!(!t.truncated);
        assert!(!t.text.contains("encrypted"), "{t:?}");
    }

    #[test]
    fn thinking_is_bounded_at_capture_and_marked_truncated() {
        let long = format!(
            r#"{{"type":"assistant","message":{{"content":[{{"type":"thinking","thinking":"{}"}}]}}}}"#,
            "word ".repeat(THINKING_MAX / 2)
        );
        let t = capture(&[&long]).thinking.expect("thinking");
        assert!(t.truncated);
        assert!(t.text.len() <= THINKING_MAX, "{}", t.text.len());
        assert!(t.text.starts_with("word "), "keeps the fitting prefix");
        assert!(!t.text.ends_with('w'), "the cut token is dropped");
    }

    #[test]
    fn disabled_or_unreadable_lines_capture_nothing() {
        let mut c = Capture::new(false);
        line(&mut c, r#"{"type":"result","result":"ignored"}"#);
        assert_eq!(c.finish(), Captured::default());
        assert_eq!(capture(&["not json", "{}"]), Captured::default());
    }
}
