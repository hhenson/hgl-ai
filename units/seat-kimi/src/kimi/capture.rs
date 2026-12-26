//! Kimi's arm of v2 `crates/seats/src/adapter/capture.rs`.

use hgl_ai_kit::adaptor::{capture::Capture, turn::str_at};
use serde_json::Value;

pub fn line(capture: &mut Capture, line: &str) {
    capture.line(line, |capture, v| {
        if str_at(v, "role") != Some("assistant") {
            return;
        }
        // Kimi exposes no reasoning field today; capture one if a stream adds it.
        for key in ["reasoning_content", "reasoning"] {
            if let Some(text) = str_at(v, key) {
                capture.thinking("summary", text);
            }
        }
        if let Some(content) = str_at(v, "content") {
            capture.summary(content);
        }
        let Some(calls) = v.get("tool_calls").and_then(Value::as_array) else {
            return;
        };
        for call in calls {
            let name = call
                .pointer("/function/name")
                .and_then(Value::as_str)
                .unwrap_or("");
            let args = call.pointer("/function/arguments").and_then(Value::as_str);
            let lower = name.to_ascii_lowercase();
            if lower == "bash" || lower == "shell" || lower.contains("command") {
                let command = args
                    .and_then(|a| serde_json::from_str::<Value>(a).ok())
                    .and_then(|v: Value| {
                        ["command", "cmd"]
                            .iter()
                            .find_map(|k| str_at(&v, k).map(String::from))
                    })
                    .or_else(|| args.map(String::from))
                    .unwrap_or_else(|| name.to_string());
                capture.command(&command, None);
            } else if matches!(
                lower.as_str(),
                "edit" | "write" | "multiedit" | "write_to_file" | "apply_patch"
            ) {
                capture.files(1);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::adaptor::capture::{Captured, THINKING_MAX, TurnAction};

    fn capture(lines: &[&str]) -> Captured {
        let mut sink = Capture::new(true);
        for l in lines {
            line(&mut sink, l);
        }
        sink.finish()
    }

    /// v2's `agy_and_kimi_are_best_effort`, the Kimi half.
    #[test]
    fn kimi_is_best_effort() {
        let k = capture(&[
            r#"{"role":"assistant","tool_calls":[{"type":"function","function":{"name":"Bash","arguments":"{\"command\":\"cargo test\"}"}},{"type":"function","function":{"name":"Edit","arguments":"{\"path\":\"src/lib.rs\"}"}}]}"#,
            r#"{"role":"assistant","content":"OK"}"#,
        ]);
        assert_eq!(k.summary.as_deref(), Some("OK"));
        assert_eq!(k.files_changed, 1);
        assert!(matches!(&k.actions[0], TurnAction::Command { argv, .. } if argv == "cargo test"));
    }

    /// v2's `agy_thinking_deltas_and_kimi_reasoning_are_best_effort`, the Kimi half.
    #[test]
    fn kimi_reasoning_is_best_effort() {
        let k = capture(&[r#"{"role":"assistant","reasoning_content":"why","content":"OK"}"#]);
        let t = k.thinking.expect("thinking");
        assert_eq!((t.kind, t.text.as_str()), ("summary", "why"));
        assert_eq!(k.summary.as_deref(), Some("OK"));
        // A stream with no thinking field exposes none.
        let k = capture(&[r#"{"role":"assistant","content":"OK"}"#]);
        assert_eq!(k.thinking, None);
    }

    #[test]
    fn disabled_or_unreadable_lines_capture_nothing() {
        let mut sink = Capture::new(false);
        line(&mut sink, r#"{"role":"assistant","content":"ignored"}"#);
        assert_eq!(sink.finish(), Captured::default());
        assert_eq!(capture(&["not json", "{}"]), Captured::default());
    }

    #[test]
    fn thinking_is_bounded_at_capture_and_marked_truncated() {
        let long = serde_json::json!({
            "role": "assistant",
            "reasoning_content": "word ".repeat(THINKING_MAX / 2),
            "content": "OK",
        });
        let t = capture(&[&long.to_string()]).thinking.unwrap();
        assert!(t.truncated && t.text.len() <= THINKING_MAX);
        assert!(t.text.starts_with("word ") && !t.text.ends_with('w'));
    }
}
