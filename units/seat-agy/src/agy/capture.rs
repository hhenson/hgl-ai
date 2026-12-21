//! Agy's arm of v2 adapter/capture.rs.
use hgl_ai_kit::adaptor::{capture::Capture, turn::str_at};
use serde_json::Value;
pub fn line(capture: &mut Capture, line: &str) {
    capture.line(line, |capture, v| {
        match str_at(v, "event") {
            Some("step_update") => {
                let step = v.get("step_update").unwrap_or(&Value::Null);
                let kind = str_at(step, "step_type").unwrap_or("").to_ascii_lowercase();
                if kind.contains("tool") || kind.contains("command") {
                    let command = ["command", "cmd", "argv"]
                        .iter()
                        .find_map(|k| str_at(step, k))
                        .or_else(|| str_at(step, "tool_name"));
                    if let Some(command) = command {
                        capture.command(command, None);
                    }
                } else if kind.contains("thinking") || kind.contains("reasoning") {
                    // Best effort: agy may stream the step as deltas or as one text.
                    // The step does not attest full text, so it is labelled a summary.
                    let text = ["text_delta", "text", "content"]
                        .iter()
                        .find_map(|k| str_at(step, k));
                    if let Some(text) = text {
                        capture.thinking_delta("summary", text);
                    }
                }
            }
            Some("result") => {
                if let Some(response) = v.pointer("/result/response").and_then(Value::as_str) {
                    capture.summary(response);
                }
            }
            _ => {}
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    fn capture(lines: &[&str]) -> hgl_ai_kit::adaptor::capture::Captured {
        let mut sink = Capture::new(true);
        for l in lines {
            line(&mut sink, l);
        }
        sink.finish()
    }

    #[test]
    fn agy_is_best_effort() {
        let a = capture(&[
            r#"{"event":"step_update","step_update":{"step_type":"run_command","command":"ls"}}"#,
            r#"{"event":"result","result":{"status":"SUCCESS","response":"OK\n"}}"#,
        ]);
        assert_eq!(a.summary.as_deref(), Some("OK\n"));
        assert_eq!(a.actions.len(), 1);
    }

    #[test]
    fn agy_thinking_deltas_are_best_effort() {
        let a = capture(&[
            r#"{"event":"step_update","step_update":{"step_type":"thinking","text_delta":"plan "}}"#,
            r#"{"event":"step_update","step_update":{"step_type":"thinking","text_delta":"the work"}}"#,
            r#"{"event":"step_update","step_update":{"step_type":"agent_response","text_delta":"OK"}}"#,
        ]);
        let t = a.thinking.expect("thinking");
        assert_eq!((t.kind, t.text.as_str()), ("summary", "plan the work"));
        // The answer is the summary, never thinking.
        assert_eq!(a.summary, None);
    }

    #[test]
    fn disabled_or_unreadable_lines_capture_nothing() {
        let mut sink = Capture::new(false);
        line(
            &mut sink,
            r#"{"event":"result","result":{"response":"ignored"}}"#,
        );
        assert_eq!(sink.finish(), Default::default());
        assert_eq!(capture(&["not json", "{}"]), Default::default());
    }

    #[test]
    fn thinking_is_bounded_at_capture_and_marked_truncated() {
        use hgl_ai_kit::adaptor::capture::THINKING_MAX;
        let long = serde_json::json!({"event":"step_update","step_update":{"step_type":"thinking","text_delta":"word ".repeat(THINKING_MAX/2)}});
        let t = capture(&[&long.to_string()]).thinking.unwrap();
        assert!(t.truncated && t.text.len() <= THINKING_MAX);
        assert!(t.text.starts_with("word ") && !t.text.ends_with('w'));
    }
}
