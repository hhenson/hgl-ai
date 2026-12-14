//! The capture sink beside [`super::Parser`] (hgl-ai#728): the runtime's closing summary,
//! the commands and file changes its tool calls made, and the thinking summary it
//! exposed (phase 4). Success and quota parsing are untouched; this only reads the same
//! streamed lines.
//!
//! Every runtime arm here is best effort: a runtime that emits a shape this does not
//! know contributes nothing, never an error. Thinking text is model output and is
//! redacted and bounded by the turn record like every other free-text field.

use std::collections::VecDeque;
use std::sync::{Mutex, PoisonError};

use hgl_ai_proto::Runtime;
use hgl_ai_proto::turns::{ACTION_MAX, THINKING_MAX, TurnAction};
use serde_json::Value;

use super::str_at;

/// Thinking text one runtime exposed, before the turn record redacts and bounds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedThinking {
    /// `summary` for the runtime's own reasoning summary, `full` for thinking text.
    pub kind: &'static str,
    pub text: String,
    pub truncated: bool,
}

/// What one turn's stream yielded.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Captured {
    pub summary: Option<String>,
    pub actions: Vec<TurnAction>,
    pub files_changed: u64,
    pub thinking: Option<CapturedThinking>,
}

/// The newest commands a running turn keeps for its reader.
pub const LIVE_TAIL: usize = 8;

/// What a turn still running has done: unlike the record, which keeps the first
/// [`ACTION_MAX`] commands, this keeps the newest [`LIVE_TAIL`] and counts them all.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LiveProgress {
    pub summary: Option<String>,
    /// The newest commands, oldest first.
    pub latest: VecDeque<TurnAction>,
    /// Commands so far, those no longer in `latest` too.
    pub commands: u64,
}

/// A running turn's [`LiveProgress`], shared with a reader beside it.
#[derive(Debug, Default)]
pub struct LiveCapture(
    Mutex<LiveProgress>,
    #[cfg(feature = "test-util")] Option<std::sync::Arc<tokio::sync::Notify>>,
);

impl LiveCapture {
    #[cfg(feature = "test-util")]
    pub fn observed(commands: std::sync::Arc<tokio::sync::Notify>) -> Self {
        Self(Default::default(), Some(commands))
    }

    pub fn so_far(&self) -> LiveProgress {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

pub struct Capture {
    runtime: Runtime,
    enabled: bool,
    captured: Captured,
    latest: VecDeque<TurnAction>,
    commands: u64,
}

impl Capture {
    pub fn new(runtime: Runtime, enabled: bool) -> Self {
        Capture {
            runtime,
            enabled,
            captured: Captured::default(),
            latest: VecDeque::new(),
            commands: 0,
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

    /// Copy what is new since the last call.
    pub fn share(&self, live: &LiveCapture) {
        #[cfg(feature = "test-util")]
        let changed = &live.1;
        let mut live = live.0.lock().unwrap_or_else(PoisonError::into_inner);
        if live.commands != self.commands {
            live.latest.clone_from(&self.latest);
            live.commands = self.commands;
            #[cfg(feature = "test-util")]
            if let Some(notify) = changed {
                notify.notify_one();
            }
        }
        if live.summary != self.captured.summary {
            live.summary.clone_from(&self.captured.summary);
        }
    }

    pub fn finish(self) -> Captured {
        self.captured
    }

    fn command(&mut self, argv: &str, exit: Option<i32>) {
        let argv = argv.trim();
        if argv.is_empty() {
            return;
        }
        let action = TurnAction::Command {
            at: hgl_ai_proto::utc_now_stamp(),
            argv: argv.to_string(),
            exit,
        };
        self.commands = self.commands.saturating_add(1);
        if self.latest.len() == LIVE_TAIL {
            self.latest.pop_front();
        }
        self.latest.push_back(action.clone());
        if self.captured.actions.len() < ACTION_MAX {
            self.captured.actions.push(action);
        }
    }

    fn files(&mut self, n: u64) {
        self.captured.files_changed = self.captured.files_changed.saturating_add(n.max(1));
    }

    fn summary(&mut self, text: &str) {
        if !text.trim().is_empty() {
            self.captured.summary = Some(text.to_string());
        }
    }

    /// A complete thinking block: appended after the previous one.
    fn thinking(&mut self, kind: &'static str, text: &str) {
        self.grow_thinking(kind, text, true);
    }

    /// A streamed thinking delta: a continuation of the current block.
    fn thinking_delta(&mut self, kind: &'static str, text: &str) {
        self.grow_thinking(kind, text, false);
    }

    /// Append thinking text, bounded at [`THINKING_MAX`]; `separate` starts a new block
    /// with a blank line. The raw text is kept until the record's sanitizer redacts it.
    ///
    /// Once the bound is reached, capture stops and the trailing whitespace-delimited
    /// token is dropped; a quoted span with spaces counts as one token. A token cut in
    /// half can no longer be recognized as a credential or a path (a URL losing the `@`
    /// of its authority, a quoted value losing its closing quote), so it must not reach
    /// the sanitizer.
    fn grow_thinking(&mut self, kind: &'static str, text: &str, mut separate: bool) {
        if if separate {
            text.trim().is_empty()
        } else {
            text.is_empty()
        } {
            return;
        }
        let t = self
            .captured
            .thinking
            .get_or_insert_with(|| CapturedThinking {
                kind,
                text: String::new(),
                truncated: false,
            });
        if t.truncated {
            return;
        }
        if t.text.is_empty() {
            separate = false;
        }
        let sep = if separate { "\n\n" } else { "" };
        if t.text.len() + sep.len() + text.len() > THINKING_MAX {
            t.truncated = true;
            if t.text.len() + sep.len() <= THINKING_MAX {
                t.text.push_str(sep);
                let room = THINKING_MAX - t.text.len();
                let end = floor_char_boundary(text, room);
                t.text.push_str(&text[..end]);
            }
            trim_partial_token(&mut t.text);
            return;
        }
        t.text.push_str(sep);
        t.text.push_str(text);
    }

    fn claude(&mut self, v: &Value) {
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
                                    self.command(command, None);
                                }
                            } else if matches!(
                                name,
                                "Edit" | "Write" | "MultiEdit" | "NotebookEdit"
                            ) {
                                self.files(1);
                            }
                        }
                        // The runtime's thinking display. Anthropic documents that
                        // nonempty thinking blocks in summarized display mode hold the
                        // runtime's summary, so this is never labelled full text.
                        // `redacted_thinking` is encrypted and is skipped.
                        Some("thinking") => {
                            if let Some(text) = str_at(block, "thinking") {
                                self.thinking("summary", text);
                            }
                        }
                        _ => {}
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
                self.thinking("summary", &text);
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
                } else if kind.contains("thinking") || kind.contains("reasoning") {
                    // Best effort: agy may stream the step as deltas or as one text.
                    // The step does not attest full text, so it is labelled a summary.
                    let text = ["text_delta", "text", "content"]
                        .iter()
                        .find_map(|k| str_at(step, k));
                    if let Some(text) = text {
                        self.thinking_delta("summary", text);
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
        // Kimi exposes no reasoning field today; capture one if a stream adds it.
        for key in ["reasoning_content", "reasoning"] {
            if let Some(text) = str_at(v, key) {
                self.thinking("summary", text);
            }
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

/// The largest index at or below `end` that is a UTF-8 boundary of `s`.
fn floor_char_boundary(s: &str, mut end: usize) -> usize {
    end = end.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    end
}

/// Whether the quote at `i` starts a span rather than sitting inside a word (an
/// apostrophe in `don't`, say).
fn starts_span(s: &str, i: usize) -> bool {
    s[..i].chars().next_back().is_none_or(|previous| {
        previous.is_whitespace() || matches!(previous, '=' | '(' | '[' | '{' | ',' | ';' | ':')
    })
}

/// Drop the last whitespace-delimited token of `s`, where a quoted span (backticks
/// included) is one token even when it contains spaces. A token cut at the bound can no
/// longer be masked: a URL loses the `@` of its authority, and a quoted value loses its
/// closing quote, so the sanitizer would see neither. Dropping the whole token is safe.
fn trim_partial_token(s: &mut String) {
    let mut open: Option<char> = None;
    let mut last = None;
    for (i, c) in s.char_indices() {
        match open {
            Some(q) => {
                if c == q {
                    open = None;
                }
            }
            None if matches!(c, '"' | '\'' | '`') && starts_span(s, i) => open = Some(c),
            None if c.is_whitespace() => last = Some(i + c.len_utf8()),
            None => {}
        }
    }
    match last {
        Some(end) => s.truncate(end),
        None => s.clear(),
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
    fn claude_thinking_is_captured_and_redacted_thinking_is_never() {
        let c = capture(
            Runtime::Claude,
            &[
                r#"{"type":"assistant","message":{"content":[
                    {"type":"thinking","thinking":"first thought"},
                    {"type":"redacted_thinking","data":"encrypted"},
                    {"type":"text","text":"OK"}]}}"#,
                r#"{"type":"assistant","message":{"content":[
                    {"type":"thinking","thinking":"second thought"}]}}"#,
            ],
        );
        let t = c.thinking.expect("thinking");
        assert_eq!(t.kind, "summary");
        assert_eq!(t.text, "first thought\n\nsecond thought");
        assert!(!t.truncated);
        assert!(!t.text.contains("encrypted"), "{t:?}");
    }

    #[test]
    fn codex_reasoning_text_and_summary_parts_are_captured() {
        let c = capture(
            Runtime::Codex,
            &[
                r#"{"type":"item.completed","item":{"type":"reasoning","text":"one"}}"#,
                r#"{"type":"item.completed","item":{"type":"reasoning","summary":[{"type":"summary_text","text":"two"},{"type":"summary_text","text":"three"}]}}"#,
                r#"{"type":"item.completed","item":{"type":"agent_message","text":"Done"}}"#,
            ],
        );
        let t = c.thinking.expect("thinking");
        assert_eq!(t.kind, "summary");
        assert_eq!(t.text, "one\n\ntwo\nthree");
        assert_eq!(c.summary.as_deref(), Some("Done"));
    }

    #[test]
    fn agy_thinking_deltas_and_kimi_reasoning_are_best_effort() {
        let a = capture(
            Runtime::Agy,
            &[
                r#"{"event":"step_update","step_update":{"step_type":"thinking","text_delta":"plan "}}"#,
                r#"{"event":"step_update","step_update":{"step_type":"thinking","text_delta":"the work"}}"#,
                r#"{"event":"step_update","step_update":{"step_type":"agent_response","text_delta":"OK"}}"#,
            ],
        );
        let t = a.thinking.expect("thinking");
        assert_eq!((t.kind, t.text.as_str()), ("summary", "plan the work"));
        // The answer is the summary, never thinking.
        assert_eq!(a.summary, None);
        let k = capture(
            Runtime::Kimi,
            &[r#"{"role":"assistant","reasoning_content":"why","content":"OK"}"#],
        );
        assert_eq!(k.thinking.unwrap().text, "why");
        assert_eq!(k.summary.as_deref(), Some("OK"));
        // A stream with no thinking field exposes none.
        let k = capture(Runtime::Kimi, &[r#"{"role":"assistant","content":"OK"}"#]);
        assert_eq!(k.thinking, None);
    }

    #[test]
    fn thinking_is_bounded_at_capture_and_marked_truncated() {
        let mut c = Capture::new(Runtime::Claude, true);
        let long = format!(
            r#"{{"type":"assistant","message":{{"content":[{{"type":"thinking","thinking":"{}"}}]}}}}"#,
            "word ".repeat(THINKING_MAX / 2)
        );
        c.line(&long);
        let t = c.finish().thinking.expect("thinking");
        assert!(t.truncated);
        assert!(t.text.len() <= THINKING_MAX, "{}", t.text.len());
        assert!(t.text.starts_with("word "), "keeps the fitting prefix");
        assert!(!t.text.ends_with('w'), "the cut token is dropped");
    }

    /// A URL credential whose authority ends past the 16 KiB bound: clipping the raw
    /// text there would leave `https://user:password` with no `@` for the sanitizer to
    /// recognize, so capture drops the incomplete token instead.
    #[test]
    fn a_url_credential_cut_at_the_thinking_boundary_is_dropped() {
        let pad = "a".repeat(THINKING_MAX - 21);
        let raw = format!("{pad} https://user:hunter2@example.com");
        let mut c = Capture::new(Runtime::Codex, true);
        c.thinking("summary", &raw);
        let t = c.finish().thinking.expect("thinking");
        assert!(t.truncated);
        let stored = hgl_ai_proto::turns::sanitize_text(&t.text, None, THINKING_MAX);
        assert!(!stored.contains("hunter2"), "password survived: {stored}");
        assert!(!stored.contains("https://user:"), "url survived: {stored}");
        assert!(stored.len() <= THINKING_MAX);
    }

    /// A quoted credential containing spaces: when the bound cuts before the closing
    /// quote, the whole value is dropped, not just its last word.
    #[test]
    fn a_quoted_credential_cut_at_the_thinking_boundary_is_dropped() {
        let pad = "a".repeat(THINKING_MAX - 20);
        let raw = format!("{pad} password=\"my secret value\"");
        let mut c = Capture::new(Runtime::Claude, true);
        c.thinking("summary", &raw);
        let t = c.finish().thinking.expect("thinking");
        assert!(t.truncated);
        let stored = hgl_ai_proto::turns::sanitize_text(&t.text, None, THINKING_MAX);
        assert!(
            !stored.contains("password=\""),
            "opening value kept: {stored}"
        );
        assert!(
            !stored.contains("\"my "),
            "part of the value kept: {stored}"
        );
        let served = hgl_ai_proto::turns::sanitize_text(&stored, None, THINKING_MAX);
        assert!(!served.contains("password=\""), "{served}");
        assert!(!served.contains("\"my "), "{served}");
    }

    /// Design §5.3: every arm's thinking is model output, so the record's sanitizer must
    /// strip credentials and home paths before the console ever sees it.
    #[test]
    fn every_runtime_thinking_is_redacted_on_publish() {
        let secret = "ghp_abcdefghijklmnopqrst";
        let home = format!("/{}/{}", "home", "someone");
        let cases = [
            (
                Runtime::Claude,
                format!(
                    r#"{{"type":"assistant","message":{{"content":[{{"type":"thinking","thinking":"Bearer {secret} {home}/notes /srv/data"}}]}}}}"#
                ),
            ),
            (
                Runtime::Codex,
                format!(
                    r#"{{"type":"item.completed","item":{{"type":"reasoning","text":"sk-{secret} {home}/notes /srv/data"}}}}"#
                ),
            ),
            (
                Runtime::Agy,
                format!(
                    r#"{{"event":"step_update","step_update":{{"step_type":"thinking","text":"{secret} {home}/notes /srv/data"}}}}"#
                ),
            ),
            (
                Runtime::Kimi,
                format!(
                    r#"{{"role":"assistant","reasoning_content":"{secret} {home}/notes /srv/data","content":"OK"}}"#
                ),
            ),
        ];
        for (runtime, line) in cases {
            let c = capture(runtime, &[&line]);
            let t = c
                .thinking
                .unwrap_or_else(|| panic!("{runtime} captured none"));
            let served =
                hgl_ai_proto::turns::sanitize_text(&t.text, Some("/work/w1/r-1"), THINKING_MAX);
            assert!(!served.contains(secret), "{runtime}: {served}");
            assert!(!served.contains(&home), "{runtime}: {served}");
            assert!(served.contains("[redacted]"), "{runtime}: {served}");
            assert!(!served.contains("/srv/data"), "{runtime}: {served}");
            assert!(served.contains("[path]"), "{runtime}: {served}");
        }
    }

    #[test]
    fn the_live_tail_rolls_on_past_the_record_cap() {
        let mut c = Capture::new(Runtime::Codex, true);
        let live = LiveCapture::default();
        let run = ACTION_MAX + 20;
        for i in 1..=run {
            c.line(&format!(
                r#"{{"type":"item.completed","item":{{"type":"command_execution","command":"step {i}"}}}}"#
            ));
            c.share(&live);
        }
        let argv = |a: &TurnAction| match a {
            TurnAction::Command { argv, .. } => argv.clone(),
            other => panic!("{other:?}"),
        };
        let so_far = live.so_far();
        assert_eq!(so_far.commands, run as u64);
        assert_eq!(
            so_far.latest.iter().map(argv).collect::<Vec<_>>(),
            (run - LIVE_TAIL + 1..=run)
                .map(|i| format!("step {i}"))
                .collect::<Vec<_>>()
        );
        let record = c.finish().actions;
        assert_eq!(record.len(), ACTION_MAX);
        assert_eq!(argv(&record[ACTION_MAX - 1]), format!("step {ACTION_MAX}"));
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
