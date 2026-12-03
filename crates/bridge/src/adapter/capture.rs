//! The capture sink beside [`super::Parser`] (hgl-ai#728 phase 3): the runtime's closing
//! summary and the commands and file changes its tool calls made. Success and quota
//! parsing are untouched; this only reads the same streamed lines.
//!
//! Thinking summaries are phase 4. Every runtime arm here is best effort: a runtime that
//! emits a shape this does not know contributes nothing, never an error.

use hgl_ai_proto::Runtime;
use hgl_ai_proto::turns::{ACTION_MAX, TurnAction};
use serde_json::Value;

use super::str_at;

/// What one turn's stream yielded.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Captured {
    pub summary: Option<String>,
    pub actions: Vec<TurnAction>,
    pub files_changed: u64,
}

pub struct Capture {
    runtime: Runtime,
    enabled: bool,
    captured: Captured,
}

impl Capture {
    pub fn new(runtime: Runtime, enabled: bool) -> Self {
        Capture {
            runtime,
            enabled,
            captured: Captured::default(),
        }
    }

    pub fn line(&mut self, line: &str) {
        if !self.enabled {
            return;
        }
        let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
            return;
        };
        match self.runtime {
            Runtime::Claude => self.claude(&v),
            Runtime::Codex => self.codex(&v),
            Runtime::Agy => self.agy(&v),
            Runtime::Kimi => self.kimi(&v),
        }
    }

    pub fn finish(self) -> Captured {
        self.captured
    }

    fn command(&mut self, argv: &str, exit: Option<i32>) {
        if self.captured.actions.len() >= ACTION_MAX {
            return;
        }
        let argv = argv.trim();
        if argv.is_empty() {
            return;
        }
        self.captured.actions.push(TurnAction::Command {
            at: hgl_ai_proto::utc_now_stamp(),
            argv: argv.to_string(),
            exit,
        });
    }

    fn files(&mut self, n: u64) {
        self.captured.files_changed = self.captured.files_changed.saturating_add(n.max(1));
    }

    fn summary(&mut self, text: &str) {
        if !text.trim().is_empty() {
            self.captured.summary = Some(text.to_string());
        }
    }

    fn claude(&mut self, v: &Value) {
        match str_at(v, "type") {
            Some("assistant") => {
                let Some(blocks) = v.pointer("/message/content").and_then(Value::as_array) else {
                    return;
                };
                for block in blocks {
                    if str_at(block, "type") != Some("tool_use") {
                        continue;
                    }
                    let name = str_at(block, "name").unwrap_or("");
                    let input = block.get("input").unwrap_or(&Value::Null);
                    if name.eq_ignore_ascii_case("bash") {
                        if let Some(command) = str_at(input, "command") {
                            self.command(command, None);
                        }
                    } else if matches!(name, "Edit" | "Write" | "MultiEdit" | "NotebookEdit") {
                        self.files(1);
                    }
                }
            }
            Some("result") => {
                if let Some(text) = str_at(v, "result") {
                    self.summary(text);
                }
            }
            _ => {}
        }
    }

    fn codex(&mut self, v: &Value) {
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
                    self.command(&command, exit);
                }
            }
            Some("file_change") => {
                let n = item
                    .get("changes")
                    .and_then(Value::as_array)
                    .map_or(1, |a| a.len() as u64);
                self.files(n);
            }
            Some("agent_message") => {
                if let Some(text) = str_at(item, "text") {
                    self.summary(text);
                }
            }
            _ => {}
        }
    }

    fn agy(&mut self, v: &Value) {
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
                        self.command(command, None);
                    }
                }
            }
            Some("result") => {
                if let Some(response) = v.pointer("/result/response").and_then(Value::as_str) {
                    self.summary(response);
                }
            }
            _ => {}
        }
    }

    fn kimi(&mut self, v: &Value) {
        if str_at(v, "role") != Some("assistant") {
            return;
        }
        if let Some(content) = str_at(v, "content") {
            self.summary(content);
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
                self.command(&command, None);
            } else if matches!(
                lower.as_str(),
                "edit" | "write" | "multiedit" | "write_to_file" | "apply_patch"
            ) {
                self.files(1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capture(runtime: Runtime, lines: &[&str]) -> Captured {
        let mut c = Capture::new(runtime, true);
        for line in lines {
            c.line(line);
        }
        c.finish()
    }

    #[test]
    fn claude_tool_calls_become_commands_and_file_changes() {
        let c = capture(
            Runtime::Claude,
            &[
                r#"{"type":"assistant","message":{"content":[
                    {"type":"tool_use","name":"Bash","input":{"command":"cargo test -p hgl-ai-proto"}},
                    {"type":"tool_use","name":"Edit","input":{"file_path":"src/lib.rs"}},
                    {"type":"tool_use","name":"Write","input":{"file_path":"src/b.rs"}},
                    {"type":"text","text":"working"}]}}"#,
                r#"{"type":"result","is_error":false,"result":"All tests passed."}"#,
            ],
        );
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
    fn codex_commands_carry_their_exit_and_agent_message_is_the_summary() {
        let c = capture(
            Runtime::Codex,
            &[
                r#"{"type":"item.completed","item":{"type":"command_execution","command":"cargo fmt --all --check","exit_code":0}}"#,
                r#"{"type":"item.completed","item":{"type":"command_execution","command":["git","status"],"exit_code":1}}"#,
                r#"{"type":"item.completed","item":{"type":"file_change","changes":[{"path":"a"},{"path":"b"}]}}"#,
                r#"{"type":"item.completed","item":{"type":"agent_message","text":"Done; two findings."}}"#,
            ],
        );
        assert_eq!(c.summary.as_deref(), Some("Done; two findings."));
        assert_eq!(c.files_changed, 2);
        assert_eq!(c.actions.len(), 2);
        assert!(
            matches!(&c.actions[1], TurnAction::Command { argv, exit, .. } if argv == "git status" && *exit == Some(1))
        );
    }

    #[test]
    fn agy_and_kimi_are_best_effort() {
        let a = capture(
            Runtime::Agy,
            &[
                r#"{"event":"step_update","step_update":{"step_type":"run_command","command":"ls"}}"#,
                r#"{"event":"result","result":{"status":"SUCCESS","response":"OK\n"}}"#,
            ],
        );
        assert_eq!(a.summary.as_deref(), Some("OK\n"));
        assert_eq!(a.actions.len(), 1);
        let k = capture(
            Runtime::Kimi,
            &[
                r#"{"role":"assistant","tool_calls":[{"type":"function","function":{"name":"Bash","arguments":"{\"command\":\"cargo test\"}"}}]}"#,
                r#"{"role":"assistant","content":"OK"}"#,
            ],
        );
        assert_eq!(k.summary.as_deref(), Some("OK"));
        assert!(matches!(&k.actions[0], TurnAction::Command { argv, .. } if argv == "cargo test"));
    }

    #[test]
    fn disabled_or_unreadable_lines_capture_nothing() {
        let mut c = Capture::new(Runtime::Claude, false);
        c.line(r#"{"type":"result","result":"ignored"}"#);
        assert_eq!(c.finish(), Captured::default());
        let c = capture(Runtime::Claude, &["not json", "{}"]);
        assert_eq!(c, Captured::default());
    }
}
